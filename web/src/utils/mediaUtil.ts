declare global {
  interface Window {
    // set by the Windows gateway, where the media directory is not
    // /media/frigate/
    frigateMediaRoot?: string;
  }
}

const DEFAULT_MEDIA_ROOT = "/media/frigate/";

/**
 * Convert the server path of a media file, such as a review thumbnail or an
 * export, to its path below the web root.
 */
export function mediaRelativePath(path: string): string {
  const normalized = path.replaceAll("\\", "/");
  const root = window.frigateMediaRoot?.replaceAll("\\", "/");

  // Windows paths do not differ by case
  if (root && normalized.toLowerCase().startsWith(root.toLowerCase())) {
    return normalized.slice(root.length);
  }

  return normalized.replace(DEFAULT_MEDIA_ROOT, "");
}
