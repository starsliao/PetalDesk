export interface MfaLogo {
  id: string;
  label: string;
  src: string;
  /** Wide marks can safely fill more of the circular icon button. */
  wide?: boolean;
}

/** Built-in service logos shown in the "常用LOGO" row. */
export const MFA_LOGOS: readonly MfaLogo[] = [
  { id: "aliyun", label: "阿里云", src: "/logos/aliyun.svg", wide: true },
  { id: "tencent-cloud", label: "腾讯云", src: "/logos/tencent-cloud.svg", wide: true },
  { id: "huawei-cloud", label: "华为云", src: "/logos/huawei-cloud.svg" },
  { id: "github", label: "GitHub", src: "/logos/github.svg" },
  { id: "gitlab", label: "GitLab", src: "/logos/gitlab.svg" },
  { id: "google", label: "Google", src: "/logos/google.svg" },
  { id: "gmail", label: "Gmail", src: "/logos/gmail.svg" },
  { id: "microsoft", label: "微软", src: "/logos/microsoft.svg" },
  { id: "aws", label: "AWS", src: "/logos/aws.svg", wide: true },
  { id: "azure", label: "Azure", src: "/logos/azure.svg" },
  { id: "amazon", label: "Amazon", src: "/logos/amazon.svg" },
  { id: "netease", label: "网易", src: "/logos/netease.png", wide: true },
  { id: "cloudflare", label: "Cloudflare", src: "/logos/cloudflare.svg", wide: true },
  { id: "binance", label: "币安", src: "/logos/binance.svg" },
  { id: "huobi", label: "火币", src: "/logos/huobi.svg" },
  { id: "firefox", label: "火狐", src: "/logos/firefox.svg" },
  { id: "okx", label: "欧易", src: "/logos/okx.svg" },
];

export const DEFAULT_MFA_ICON = "🔐";
const LOGO_PREFIX = "logo:";
const LOGO_ID_PATTERN = /^[a-z0-9-]{1,24}$/;
const LOGO_BY_ID = new Map(MFA_LOGOS.map((logo) => [logo.id, logo]));

/** Returns the logo id stored in an icon value, or null for emoji icons. */
export function logoIdFromIcon(value: string | null | undefined): string | null {
  const trimmed = value?.trim() ?? "";
  if (!trimmed.startsWith(LOGO_PREFIX)) return null;
  const id = trimmed.slice(LOGO_PREFIX.length);
  return LOGO_ID_PATTERN.test(id) ? id : null;
}

/** Returns the built-in logo for an icon value, or null for emoji/unknown logos. */
export function logoFromIcon(value: string | null | undefined): MfaLogo | null {
  const id = logoIdFromIcon(value);
  return id ? LOGO_BY_ID.get(id) ?? null : null;
}

/** Normalizes an icon to one emoji grapheme or a `logo:<id>` token. */
export function normalizeMfaIcon(value: string | null | undefined): string {
  const trimmed = value?.trim() ?? "";
  if (logoFromIcon(trimmed)) return trimmed;
  // Never render a `logo:` token as text if the id is not in the built-in set.
  if (!trimmed || trimmed.startsWith(LOGO_PREFIX)) return DEFAULT_MFA_ICON;
  const segmenter = new Intl.Segmenter(undefined, { granularity: "grapheme" });
  return segmenter.segment(trimmed)[Symbol.iterator]().next().value?.segment || DEFAULT_MFA_ICON;
}

/** The custom-emoji input should stay empty while a service logo is selected. */
export function emojiInputValue(value: string | null | undefined): string {
  return logoIdFromIcon(value) ? "" : value ?? "";
}

/** Human-readable label for a stored icon, used by accessible controls. */
export function mfaIconLabel(value: string | null | undefined): string {
  return logoFromIcon(value)?.label ?? normalizeMfaIcon(value);
}
