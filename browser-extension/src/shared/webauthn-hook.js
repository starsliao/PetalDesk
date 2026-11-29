(function installPetalDeskWebAuthnHook(root) {
  "use strict";

  if (!root || !root.navigator || !root.navigator.credentials) return;
  if (root.top && root.top !== root) return;
  if (typeof root.PublicKeyCredential !== "function") return;

  const credentials = root.navigator.credentials;
  const originalCreate = credentials.create.bind(credentials);
  const originalGet = credentials.get.bind(credentials);
  const REQUEST_TIMEOUT_MS = 120_000;
  const PROBE_TIMEOUT_MS = 250;

  let bridgeAvailable = false;
  let bridgeProbe = null;

  root.addEventListener("message", (event) => {
    if (event.source !== root) return;
    if (event.data && event.data.type === "petaldesk.passkey.disconnected") {
      bridgeAvailable = false;
    }
  });

  function toBase64Url(value) {
    if (value == null) return "";
    let bytes = null;
    if (value instanceof ArrayBuffer) {
      bytes = new Uint8Array(value);
    } else if (ArrayBuffer.isView(value)) {
      bytes = new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
    }
    if (!bytes) return "";
    let binary = "";
    const chunk = 0x8000;
    for (let index = 0; index < bytes.length; index += chunk) {
      binary += String.fromCharCode.apply(null, bytes.subarray(index, index + chunk));
    }
    return root.btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/g, "");
  }

  function fromBase64Url(value) {
    const normalized = String(value == null ? "" : value).replace(/-/g, "+").replace(/_/g, "/");
    const padded = `${normalized}${"=".repeat((4 - (normalized.length % 4)) % 4)}`;
    const binary = root.atob(padded);
    const bytes = new Uint8Array(binary.length);
    for (let index = 0; index < binary.length; index += 1) {
      bytes[index] = binary.charCodeAt(index);
    }
    return bytes.buffer;
  }

  function probeBridge() {
    if (bridgeAvailable) return Promise.resolve(true);
    if (bridgeProbe) return bridgeProbe;
    bridgeProbe = new Promise((resolve) => {
      let settled = false;
      const finish = (value) => {
        if (settled) return;
        settled = true;
        root.removeEventListener("message", onMessage);
        bridgeProbe = null;
        bridgeAvailable = value;
        resolve(value);
      };
      const onMessage = (event) => {
        if (event.source !== root) return;
        if (!event.data || event.data.type !== "petaldesk.passkey.ready") return;
        finish(true);
      };
      root.addEventListener("message", onMessage);
      root.postMessage({ type: "petaldesk.passkey.hello" }, "*");
      root.setTimeout(() => finish(false), PROBE_TIMEOUT_MS);
    });
    return bridgeProbe;
  }

  function randomRequestId() {
    if (root.crypto && typeof root.crypto.randomUUID === "function") {
      return `pdk-${root.crypto.randomUUID()}`;
    }
    const bytes = new Uint8Array(16);
    root.crypto.getRandomValues(bytes);
    return `pdk-${Array.from(bytes, (value) => value.toString(16).padStart(2, "0")).join("")}`;
  }

  function postRequest(request) {
    return new Promise((resolve) => {
      const requestId = randomRequestId();
      let timer = null;
      const onMessage = (event) => {
        if (event.source !== root) return;
        if (!event.data || event.data.type !== "petaldesk.passkey.response") return;
        if (event.data.requestId !== requestId) return;
        cleanup();
        resolve(event.data);
      };
      const cleanup = () => {
        root.removeEventListener("message", onMessage);
        if (timer != null) root.clearTimeout(timer);
      };
      timer = root.setTimeout(() => {
        cleanup();
        resolve({
          type: "petaldesk.passkey.response",
          requestId,
          ok: false,
          error: { code: "timeout", message: "飞花通行密钥请求超时" },
        });
      }, REQUEST_TIMEOUT_MS);
      root.addEventListener("message", onMessage);
      root.postMessage({ type: "petaldesk.passkey.request", requestId, ...request }, "*");
    });
  }

  function normalizeParams(value) {
    if (!Array.isArray(value)) return [];
    return value
      .filter((item) => item && item.type === "public-key" && Number.isInteger(item.alg))
      .map((item) => ({ type: "public-key", alg: item.alg }));
  }

  function isSecurePage() {
    if (!root.location) return false;
    if (root.location.protocol === "https:") return true;
    return ["localhost", "127.0.0.1", "[::1]", "::1"].includes(root.location.hostname);
  }

  function serializeCreateOptions(publicKey) {
    if (!isSecurePage()) return null;
    if (!publicKey || !publicKey.rp || !publicKey.rp.id) return null;
    if (!publicKey.challenge || !publicKey.user || !publicKey.user.id) return null;
    const params = normalizeParams(publicKey.pubKeyCredParams);
    if (!params.length) return null;
    const selection = publicKey.authenticatorSelection && typeof publicKey.authenticatorSelection === "object"
      ? publicKey.authenticatorSelection
      : {};
    if (selection.authenticatorAttachment === "cross-platform") return null;
    if (publicKey.attestation === "direct" || publicKey.attestation === "enterprise") return null;
    const extensions = publicKey.extensions && typeof publicKey.extensions === "object"
      ? publicKey.extensions
      : {};
    if (extensions.prf || extensions.largeBlob || extensions.credBlob || extensions.hmacCreateSecret) return null;
    const residentKey = selection.requireResidentKey === true
      || selection.residentKey === "required"
      || selection.residentKey === "preferred"
      || selection.residentKey == null;
    const excludeCredentials = Array.isArray(publicKey.excludeCredentials)
      ? publicKey.excludeCredentials
        .filter((item) => item && item.type === "public-key" && item.id != null)
        .map((item) => ({
          type: "public-key",
          id: toBase64Url(item.id),
          transports: Array.isArray(item.transports) ? item.transports.slice(0, 8) : [],
        }))
      : [];
    return {
      rp: { id: String(publicKey.rp.id), name: String(publicKey.rp.name || "") },
      user: {
        id: toBase64Url(publicKey.user.id),
        name: String(publicKey.user.name || ""),
        displayName: String(publicKey.user.displayName || ""),
      },
      challenge: toBase64Url(publicKey.challenge),
      pubKeyCredParams: params,
      timeout: Number.isFinite(publicKey.timeout) ? publicKey.timeout : undefined,
      attestation: publicKey.attestation || "none",
      authenticatorSelection: {
        authenticatorAttachment: selection.authenticatorAttachment || "platform",
        residentKey: residentKey ? "required" : "discouraged",
        requireResidentKey: residentKey,
        userVerification: selection.userVerification || "preferred",
      },
      excludeCredentials,
      extensions,
      hint: publicKey.hint,
    };
  }

  function serializeGetOptions(options) {
    if (!isSecurePage()) return null;
    const publicKey = options && options.publicKey;
    if (!publicKey || !publicKey.challenge || !publicKey.rpId) return null;
    if (options.mediation === "conditional" || options.mediation === "silent") return null;
    if (options.signal && options.signal.aborted) return null;
    const allowCredentials = Array.isArray(publicKey.allowCredentials)
      ? publicKey.allowCredentials
        .filter((item) => item && item.type === "public-key" && item.id != null)
        .map((item) => ({
          type: "public-key",
          id: toBase64Url(item.id),
          transports: Array.isArray(item.transports) ? item.transports.slice(0, 8) : [],
        }))
      : [];
    return {
      challenge: toBase64Url(publicKey.challenge),
      rpId: String(publicKey.rpId),
      allowCredentials,
      userVerification: publicKey.userVerification || "preferred",
      timeout: Number.isFinite(publicKey.timeout) ? publicKey.timeout : undefined,
      mediation: options.mediation || "optional",
    };
  }

  function defineValue(target, name, value) {
    Object.defineProperty(target, name, {
      configurable: true,
      enumerable: true,
      value,
    });
  }

  function buildAttestationCredential(result) {
    const response = Object.create(root.AuthenticatorAttestationResponse.prototype);
    const clientDataJSON = fromBase64Url(result.clientDataJSON);
    const attestationObject = fromBase64Url(result.attestationObject);
    const authenticatorData = fromBase64Url(result.authenticatorData);
    const publicKey = fromBase64Url(result.publicKey);
    defineValue(response, "clientDataJSON", clientDataJSON);
    defineValue(response, "attestationObject", attestationObject);
    defineValue(response, "getAuthenticatorData", () => authenticatorData);
    defineValue(response, "getPublicKey", () => publicKey);
    defineValue(response, "getPublicKeyAlgorithm", () => Number(result.publicKeyAlgorithm));
    defineValue(response, "getTransports", () => Object.freeze(Array.from(result.transports || [])));
    defineValue(response, "toJSON", () => ({
      clientDataJSON: String(result.clientDataJSON),
      attestationObject: String(result.attestationObject),
      authenticatorData: String(result.authenticatorData),
      publicKey: String(result.publicKey),
      publicKeyAlgorithm: Number(result.publicKeyAlgorithm),
      transports: Array.from(result.transports || []),
    }));

    const credential = Object.create(root.PublicKeyCredential.prototype);
    defineValue(credential, "id", String(result.id));
    defineValue(credential, "rawId", fromBase64Url(result.rawId));
    defineValue(credential, "type", "public-key");
    defineValue(credential, "response", response);
    defineValue(credential, "authenticatorAttachment", "platform");
    defineValue(credential, "getClientExtensionResults", () => ({}));
    defineValue(credential, "toJSON", () => ({
      id: String(result.id),
      rawId: String(result.rawId),
      response: {
        clientDataJSON: String(result.clientDataJSON),
        attestationObject: String(result.attestationObject),
        authenticatorData: String(result.authenticatorData),
        publicKey: String(result.publicKey),
        publicKeyAlgorithm: Number(result.publicKeyAlgorithm),
        transports: Array.from(result.transports || []),
      },
      type: "public-key",
      clientExtensionResults: {},
      authenticatorAttachment: "platform",
    }));
    return credential;
  }

  function buildAssertionCredential(result) {
    const response = Object.create(root.AuthenticatorAssertionResponse.prototype);
    const clientDataJSON = fromBase64Url(result.clientDataJSON);
    const authenticatorData = fromBase64Url(result.authenticatorData);
    const signature = fromBase64Url(result.signature);
    const userHandle = result.userHandle ? fromBase64Url(result.userHandle) : null;
    defineValue(response, "clientDataJSON", clientDataJSON);
    defineValue(response, "authenticatorData", authenticatorData);
    defineValue(response, "signature", signature);
    defineValue(response, "userHandle", userHandle);
    defineValue(response, "getAuthenticatorData", () => authenticatorData);
    defineValue(response, "getSignature", () => signature);
    defineValue(response, "getUserHandle", () => userHandle);
    defineValue(response, "toJSON", () => ({
      clientDataJSON: String(result.clientDataJSON),
      authenticatorData: String(result.authenticatorData),
      signature: String(result.signature),
      userHandle: result.userHandle ? String(result.userHandle) : null,
    }));

    const credential = Object.create(root.PublicKeyCredential.prototype);
    defineValue(credential, "id", String(result.id));
    defineValue(credential, "rawId", fromBase64Url(result.rawId));
    defineValue(credential, "type", "public-key");
    defineValue(credential, "response", response);
    defineValue(credential, "authenticatorAttachment", "platform");
    defineValue(credential, "getClientExtensionResults", () => ({}));
    defineValue(credential, "toJSON", () => ({
      id: String(result.id),
      rawId: String(result.rawId),
      response: {
        clientDataJSON: String(result.clientDataJSON),
        authenticatorData: String(result.authenticatorData),
        signature: String(result.signature),
        userHandle: result.userHandle ? String(result.userHandle) : null,
      },
      type: "public-key",
      clientExtensionResults: {},
      authenticatorAttachment: "platform",
    }));
    return credential;
  }

  function passkeyError(name, message) {
    const error = new Error(message || name);
    error.name = name;
    return error;
  }

  function errorNameForCode(code) {
    if (code === "passkey_credential_excluded") return "InvalidStateError";
    if (code === "passkey_invalid_rp_id" || code === "passkey_rp_id_mismatch") return "SecurityError";
    return "NotAllowedError";
  }

  credentials.create = async function create(options) {
    const publicKey = options && options.publicKey;
    if (!publicKey) return originalCreate(options);
    if (options.signal && options.signal.aborted) return originalCreate(options);
    const serialized = serializeCreateOptions(publicKey);
    if (!serialized) return originalCreate(options);
    if (!(await probeBridge())) return originalCreate(options);

    let response = null;
    try {
      response = await postRequest({ kind: "create", options: serialized });
    } catch (_error) {
      return originalCreate(options);
    }
    if (!response || response.type !== "petaldesk.passkey.response") return originalCreate(options);
    if (!response.ok) {
      const code = response.error && response.error.code;
      if (["no-credentials", "algorithm-unsupported", "fallback", "native-disconnected"].includes(code)) {
        return originalCreate(options);
      }
      throw passkeyError(errorNameForCode(code), response.error && response.error.message || "已取消创建通行密钥");
    }
    return buildAttestationCredential(response.result);
  };

  credentials.get = async function get(options) {
    const serialized = serializeGetOptions(options);
    if (!serialized) return originalGet(options);
    if (!(await probeBridge())) return originalGet(options);

    let response = null;
    try {
      response = await postRequest({ kind: "get", options: serialized });
    } catch (_error) {
      return originalGet(options);
    }
    if (!response || response.type !== "petaldesk.passkey.response") return originalGet(options);
    if (!response.ok) {
      const code = response.error && response.error.code;
      if (["no-credentials", "passkey_credential_not_found", "fallback", "native-disconnected"].includes(code)) {
        return originalGet(options);
      }
      throw passkeyError(errorNameForCode(code), response.error && response.error.message || "已取消使用通行密钥");
    }
    return buildAssertionCredential(response.result);
  };
})(typeof window !== "undefined" ? window : globalThis);

