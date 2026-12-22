const ARCHIVE_SUFFIXES = [
  ".tar.gz",
  ".tar.xz",
  ".tar.zst",
  ".tgz",
  ".txz",
  ".tzst",
  ".zip",
  ".jar",
  ".rar",
  ".7z",
  ".tar",
] as const;

const KNOWN_SUFFIXES = [...ARCHIVE_SUFFIXES, ".gz", ".xz", ".zst"] as const;

/** Vrai si le nom est une partie numérotée (`archive.zip.001`). */
export function isVolumePartName(fileName: string): boolean {
  return /\.\d{3}$/.test(fileName);
}

/** Suffixe d'archive reconnu, en conservant les doubles extensions TAR. */
export function archiveSuffix(fileName: string): string | null {
  const candidate = fileName.replace(/\.\d{3}$/, "");
  const lower = candidate.toLowerCase();
  return (
    ARCHIVE_SUFFIXES.find((suffix) => lower.endsWith(suffix)) ?? null
  );
}

/**
 * Construit une base de volumes ouvrable : le suffixe de la source est
 * conservé ou réimposé. Une base déjà numérotée est refusée.
 */
export function ensureVolumeBase(
  destination: string,
  sourceName: string,
): string | null {
  if (!destination || isVolumePartName(destination)) return null;
  const suffix = archiveSuffix(sourceName);
  if (!suffix) return null;
  if (destination.toLowerCase().endsWith(suffix)) return destination;

  const lower = destination.toLowerCase();
  const known = KNOWN_SUFFIXES.find((candidate) => lower.endsWith(candidate));
  if (known) {
    return `${destination.slice(0, -known.length)}${suffix}`;
  }
  return `${destination}${suffix}`;
}
