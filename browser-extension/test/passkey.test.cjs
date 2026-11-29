"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

function b64url(value) {
  return Buffer.from(value).toString("base64url");
}

function bytes(value) {
  return new TextEncoder().encode(value).buffer;
}

function createOptions() {
  return {
    publicKey: {
      rp: { id: "example.com", name: "Example" },
      user: { id: bytes("user-1"), name: "alice@example.com", displayName: "Alice" },
      challenge: bytes("challenge-1"),
      pubKeyCredParams: [{ type: "public-key", alg: -7 }],
      timeout: 60_000,
      attestation: "none",
      authenticatorSelection: {
        authenticatorAttachment: "platform",
        residentKey: "required",
        userVerification: "preferred",
      },
      excludeCredentials: [
        { type: "public-key", id: bytes("existing"), transports: ["internal"] },
      ],
    },
  };
}

function getOptions() {
  return {
    publicKey: {
      challenge: bytes("challenge-2"),
      rpId: "example.com",
      allowCredentials: [{ type: "public-key", id: bytes("cred-1"), transports: ["internal"] }],
      userVerification: "preferred",
      timeout: 60_000,
    },
  };
}

function createResult() {
  return {
    id: b64url("cred-1"),
    rawId: b64url("cred-1"),
    attestationObject: b64url("attestation"),
    clientDataJSON: b64url('{"type":"webauthn.create"}'),
    authenticatorData: b64url("auth-data"),
    publicKey: b64url("cose-key"),
    publicKeyAlgorithm: -7,
    transports: ["internal", "hybrid"],
    userHandle: b64url("user-1"),
  };
}

function assertionResult() {
  return {
    id: b64url("cred-1"),
    rawId: b64url("cred-1"),
    clientDataJSON: b64url('{"type":"webauthn.get"}'),
    authenticatorData: b64url("assertion-data"),
    signature: b64url("signature"),
    userHandle: b64url("user-1"),
  };
}

function createWindow({ onCreate, onGet, replyReady = true } = {}) {
  const listeners = new Map();
  const posted = [];
  const originalCreate = async () => "native-create";
  const originalGet = async () => "native-get";
  const credentials = { create: originalCreate, get: originalGet };
  function PublicKeyCredential() {}
  function AuthenticatorAttestationResponse() {}
  function AuthenticatorAssertionResponse() {}

  function emit(event) {
    for (const listener of Array.from(listeners.get("message") || [])) {
      listener(event);
    }
  }

  const window = {
    navigator: { credentials },
    location: { protocol: "https:", hostname: "example.com" },
    PublicKeyCredential,
    AuthenticatorAttestationResponse,
    AuthenticatorAssertionResponse,
    crypto: { randomUUID: () => "request-1" },
    btoa: (value) => Buffer.from(value, "binary").toString("base64"),
    atob: (value) => Buffer.from(value, "base64").toString("binary"),
    addEventListener(type, listener) {
      const current = listeners.get(type) || [];
      current.push(listener);
      listeners.set(type, current);
    },
    removeEventListener(type, listener) {
      const current = listeners.get(type);
      if (!current) return;
      listeners.set(type, current.filter((item) => item !== listener));
    },
    postMessage(message) {
      posted.push(message);
      if (message.type === "petaldesk.passkey.hello") {
        if (replyReady) {
          queueMicrotask(() => emit({
            source: window,
            data: { type: "petaldesk.passkey.ready" },
          }));
        }
        return;
      }
      if (message.type === "petaldesk.passkey.request") {
        queueMicrotask(() => {
          const response = message.kind === "create"
            ? onCreate && onCreate(message)
            : onGet && onGet(message);
          emit({
            source: window,
            data: {
              type: "petaldesk.passkey.response",
              requestId: message.requestId,
              ...(response || { ok: false, error: { code: "denied", message: "denied" } }),
            },
          });
        });
      }
    },
    setTimeout: (callback, delay) => setTimeout(callback, delay),
    clearTimeout: (timer) => clearTimeout(timer),
  };
  return { window, posted, credentials, originalCreate, originalGet };
}

function loadHook() {
  const source = fs.readFileSync(
    path.join(__dirname, "..", "src", "shared", "webauthn-hook.js"),
    "utf8",
  );
  vm.runInThisContext(source, { filename: "webauthn-hook.js" });
}

test("the hook serializes create options and reconstructs a PublicKeyCredential", async () => {
  const harness = createWindow({ onCreate: () => ({ ok: true, result: createResult() }) });
  global.window = harness.window;
  loadHook();

  const credential = await harness.window.navigator.credentials.create(createOptions());

  assert.equal(credential.id, b64url("cred-1"));
  assert.ok(credential.rawId instanceof ArrayBuffer);
  assert.equal(credential.type, "public-key");
  assert.equal(credential.authenticatorAttachment, "platform");
  assert.equal(
    new TextDecoder().decode(credential.response.clientDataJSON),
    '{"type":"webauthn.create"}',
  );
  assert.equal(new TextDecoder().decode(credential.response.getPublicKey()), "cose-key");
  assert.equal(credential.response.getPublicKeyAlgorithm(), -7);
  assert.deepEqual(Array.from(credential.response.getTransports()), ["internal", "hybrid"]);

  const request = harness.posted.find((message) => message.type === "petaldesk.passkey.request");
  assert.ok(request);
  assert.equal(request.kind, "create");
  assert.equal(request.options.rp.id, "example.com");
  assert.equal(request.options.user.id, b64url("user-1"));
  assert.equal(request.options.challenge, b64url("challenge-1"));
  assert.deepEqual(request.options.pubKeyCredParams, [{ type: "public-key", alg: -7 }]);
  assert.equal(request.options.authenticatorSelection.residentKey, "required");
  assert.equal(request.options.excludeCredentials[0].id, b64url("existing"));
});

test("the hook reconstructs an assertion response", async () => {
  const harness = createWindow({ onGet: () => ({ ok: true, result: assertionResult() }) });
  global.window = harness.window;
  loadHook();

  const credential = await harness.window.navigator.credentials.get(getOptions());

  assert.equal(credential.id, b64url("cred-1"));
  assert.ok(credential.response.signature instanceof ArrayBuffer);
  assert.equal(new TextDecoder().decode(credential.response.getSignature()), "signature");
  assert.equal(new TextDecoder().decode(credential.response.getUserHandle()), "user-1");
  assert.equal(new TextDecoder().decode(credential.response.clientDataJSON), '{"type":"webauthn.get"}');

  const request = harness.posted.find((message) => message.type === "petaldesk.passkey.request");
  assert.equal(request.kind, "get");
  assert.equal(request.options.rpId, "example.com");
  assert.equal(request.options.challenge, b64url("challenge-2"));
  assert.equal(request.options.allowCredentials[0].id, b64url("cred-1"));
});

test("the hook falls back to the browser when no content script answers", async () => {
  const harness = createWindow({ replyReady: false });
  global.window = harness.window;
  loadHook();

  const result = await harness.window.navigator.credentials.create(createOptions());
  assert.equal(result, "native-create");
  assert.equal(harness.posted.filter((message) => message.type === "petaldesk.passkey.request").length, 0);
});

test("the hook falls back when no passkey matches", async () => {
  const harness = createWindow({
    onGet: () => ({ ok: false, error: { code: "no-credentials", message: "none" } }),
  });
  global.window = harness.window;
  loadHook();

  const result = await harness.window.navigator.credentials.get(getOptions());
  assert.equal(result, "native-get");
});

test("a denied request becomes NotAllowedError", async () => {
  const harness = createWindow({
    onCreate: () => ({ ok: false, error: { code: "denied", message: "cancelled" } }),
  });
  global.window = harness.window;
  loadHook();

  await assert.rejects(
    () => harness.window.navigator.credentials.create(createOptions()),
    { name: "NotAllowedError", message: "cancelled" },
  );
});

test("conditional mediation and direct attestation stay on the native path", async () => {
  const harness = createWindow();
  global.window = harness.window;
  loadHook();

  const conditional = await harness.window.navigator.credentials.get({
    ...getOptions(),
    mediation: "conditional",
  });
  assert.equal(conditional, "native-get");

  const direct = await harness.window.navigator.credentials.create({
    publicKey: { ...createOptions().publicKey, attestation: "direct" },
  });
  assert.equal(direct, "native-create");
  assert.equal(harness.posted.filter((message) => message.type === "petaldesk.passkey.request").length, 0);
});

test("insecure pages stay on the native path", async () => {
  const harness = createWindow();
  harness.window.location = { protocol: "http:", hostname: "example.com" };
  global.window = harness.window;
  loadHook();

  const result = await harness.window.navigator.credentials.create(createOptions());
  assert.equal(result, "native-create");
  assert.equal(harness.posted.filter((message) => message.type === "petaldesk.passkey.request").length, 0);
});
