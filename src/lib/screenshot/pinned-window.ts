/**
 * Height that keeps a pinned screenshot at its captured aspect ratio.
 *
 * Returns `null` while the image dimensions are still unknown (aspect ratio 0),
 * so a resize event that arrives before the image decodes cannot squash or
 * stretch the pinned window.
 */
export function pinnedWindowHeight(width: number, aspectRatio: number): number | null {
  if (!(width > 0) || !(aspectRatio > 0)) return null;
  return Math.max(1, Math.round(width / aspectRatio));
}
