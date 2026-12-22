import { describe, expect, it } from "vitest";
import {
  archiveSuffix,
  ensureVolumeBase,
  isVolumePartName,
} from "./volumes";

describe("volumes", () => {
  it("reconnaît les parties numérotées sans confondre une archive simple", () => {
    expect(isVolumePartName("archive.zip.001")).toBe(true);
    expect(isVolumePartName("archive.zip.12")).toBe(false);
    expect(isVolumePartName("archive.zip")).toBe(false);
    expect(archiveSuffix("archive.tar.gz.001")).toBe(".tar.gz");
  });

  it("conserve ou réimpose le suffixe de la source", () => {
    expect(ensureVolumeBase("transfert/copie", "archive.zip")).toBe(
      "transfert/copie.zip",
    );
    expect(ensureVolumeBase("copie.7z", "archive.zip")).toBe("copie.zip");
    expect(ensureVolumeBase("copie.tar.xz", "archive.tar.gz")).toBe(
      "copie.tar.gz",
    );
    expect(ensureVolumeBase("copie.tgz", "archive.tar.gz")).toBe(
      "copie.tar.gz",
    );
  });

  it("refuse les bases numérotées ou sans format source connu", () => {
    expect(ensureVolumeBase("copie.001", "archive.zip")).toBeNull();
    expect(ensureVolumeBase("copie.zip.001", "archive.zip")).toBeNull();
    expect(ensureVolumeBase("copie", "archive.txt")).toBeNull();
    expect(ensureVolumeBase("", "archive.zip")).toBeNull();
  });
});
