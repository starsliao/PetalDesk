import { describe, expect, it } from "vitest";
import { MFA_LOGOS, emojiInputValue, logoFromIcon, normalizeMfaIcon } from "./mfa-icons";

describe("mfa icon helpers", () => {
  it("keeps logo tokens and normalizes emoji values", () => {
    expect(normalizeMfaIcon("logo:aliyun")).toBe("logo:aliyun");
    expect(normalizeMfaIcon("  logo:github  ")).toBe("logo:github");
    expect(normalizeMfaIcon("🛡️")).toBe("🛡️");
    expect(normalizeMfaIcon("🔐 extra")).toBe("🔐");
    expect(normalizeMfaIcon("logo:does-not-exist")).toBe("🔐");
    expect(normalizeMfaIcon("")).toBe("🔐");
  });

  it("resolves built-in service logos", () => {
    expect(logoFromIcon("logo:aliyun")?.label).toBe("阿里云");
    expect(logoFromIcon("logo:okx")?.src).toBe("/logos/okx.svg");
    expect(logoFromIcon("logo:does-not-exist")).toBeNull();
    expect(logoFromIcon("🔐")).toBeNull();
  });

  it("keeps logo tokens out of the custom emoji input", () => {
    expect(emojiInputValue("logo:aliyun")).toBe("");
    expect(emojiInputValue("🛡️")).toBe("🛡️");
  });

  it("defines the full set of built-in logos with unique ids", () => {
    const ids = MFA_LOGOS.map((logo) => logo.id);
    expect(new Set(ids).size).toBe(ids.length);
    expect(MFA_LOGOS.map((logo) => logo.id)).toEqual([
      "aliyun",
      "tencent-cloud",
      "huawei-cloud",
      "github",
      "gitlab",
      "google",
      "gmail",
      "microsoft",
      "aws",
      "azure",
      "amazon",
      "netease",
      "cloudflare",
      "binance",
      "huobi",
      "firefox",
      "okx",
    ]);
  });
});
