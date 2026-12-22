import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import App from "./App";
import { open } from "@tauri-apps/plugin-dialog";
import {
  listArchive,
  testArchive,
} from "./lib/archiveApi";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT =
  true;

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(() => Promise.resolve(() => {})),
}));
vi.mock("@tauri-apps/api/webview", () => ({
  getCurrentWebview: vi.fn(() => ({
    onDragDropEvent: vi.fn(() => Promise.resolve(() => {})),
  })),
}));
vi.mock("@tauri-apps/plugin-dialog", () => ({
  open: vi.fn(),
  save: vi.fn(),
}));
vi.mock("@tauri-apps/plugin-opener", () => ({
  openPath: vi.fn(() => Promise.resolve()),
}));
vi.mock("./lib/archiveApi", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./lib/archiveApi")>();
  return {
    ...actual,
    listArchive: vi.fn(),
    extractArchive: vi.fn(),
    createSevenz: vi.fn(),
    createTar: vi.fn(),
    createZip: vi.fn(),
    splitArchive: vi.fn(),
    testArchive: vi.fn(),
    previewEntry: vi.fn(),
    checksumArchive: vi.fn(),
    exportChecksum: vi.fn(),
    cancelOperation: vi.fn(() => Promise.resolve()),
  };
});

const entry = {
  path: "note.txt",
  size: 3,
  compressedSize: 3,
  isDir: false,
  encrypted: null,
};

function button(label: string): HTMLButtonElement {
  const element = Array.from(document.querySelectorAll("button")).find(
    (candidate) => candidate.textContent?.includes(label),
  );
  if (!(element instanceof HTMLButtonElement)) {
    throw new Error(`Bouton introuvable : ${label}`);
  }
  return element;
}

async function click(label: string): Promise<void> {
  await act(async () => {
    button(label).dispatchEvent(new MouseEvent("click", { bubbles: true }));
  });
}

describe("App — sessions et retry", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    localStorage.clear();
    vi.clearAllMocks();
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
    vi.mocked(open).mockResolvedValue("/tmp/archive.zip");
    vi.mocked(listArchive).mockResolvedValue([entry]);
  });

  afterEach(async () => {
    await act(async () => root.unmount());
    container.remove();
  });

  it("rejue testArchive après un mot de passe requis", async () => {
    vi.mocked(testArchive).mockRejectedValueOnce({
      kind: "passwordRequired",
      message: "Mot de passe requis",
    });
    await act(async () => root.render(<App />));
    await click("Ouvrir une archive");
    await click("Tester");

    expect(document.querySelector('[role="dialog"]')).not.toBeNull();
    vi.mocked(listArchive).mockClear();
    vi.mocked(testArchive).mockResolvedValueOnce({
      files: 1,
      bytes: 3,
      elapsedMs: 1,
    });
    const input = document.querySelector<HTMLInputElement>(
      '[role="dialog"] input[type="password"]',
    );
    expect(input).not.toBeNull();
    await act(async () => {
      input!.dispatchEvent(
        new KeyboardEvent("keydown", { key: "Enter", bubbles: true }),
      );
    });

    expect(testArchive).toHaveBeenCalledTimes(2);
    expect(listArchive).not.toHaveBeenCalled();
  });

  it("sort du mode création après une ouverture réussie", async () => {
    vi.mocked(open)
      .mockResolvedValueOnce(["/tmp/source.txt"])
      .mockResolvedValueOnce("/tmp/archive.zip");
    await act(async () => root.render(<App />));
    await click("Nouvelle archive");
    expect(document.querySelector(".create-panel")).not.toBeNull();

    await click("Ouvrir une archive");
    expect(document.querySelector(".create-panel")).toBeNull();
    expect(document.querySelector(".archive-view")).not.toBeNull();
  });
});
