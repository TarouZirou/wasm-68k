import type { BrowserBinaryStore } from "./storage.js";

export type RomTarget = "ipl" | "cgrom" | "scsi";

export interface VerifiedAssetSpec {
  readonly name: string;
  readonly size: number;
  readonly sha256: string;
}

export const sharpAssets = {
  x68000: {
    ipl: { name: "IPLROM.DAT", size: 131_072, sha256: "8ead1d0f4ebb9c59a7fa118596f819e191c310442a00c56ab5ec5e9e7a189677" },
  },
  xvi: {
    ipl: { name: "IPLROMXV.DAT", size: 131_072, sha256: "743436ba571b73ba7d9e12cde2767d05f2885e1ec275fbc3cd0904994675b79a" },
  },
  x68030: {
    ipl: { name: "IPLROM30.DAT", size: 131_072, sha256: "bdba942ab9c633a3172fbf1a8579849df52c0eeb0da8a3411402f4564d035a27" },
  },
} as const;

export const human302: VerifiedAssetSpec = {
  name: "HUMAN302.XDF",
  size: 1_261_568,
  sha256: "bc814dab949f517ec3fb5b5b0e71f2adb468107ae0c431ee92ec38b30b031833",
};

/** Sharp公式配布物を取得し、サイズとSHA-256を検証した上でバイト列を返す。 */
export async function fetchVerifiedSharpAsset(asset: VerifiedAssetSpec): Promise<Uint8Array> {
  const response = await fetch(`${import.meta.env.BASE_URL}sharp/${asset.name}`);
  if (!response.ok) throw new Error(`${asset.name}の取得に失敗しました (${response.status})`);
  const bytes = new Uint8Array(await response.arrayBuffer());
  if (bytes.byteLength !== asset.size) {
    throw new Error(`${asset.name}のサイズが公式配布物と一致しません`);
  }
  const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
  const actual = [...digest].map((byte) => byte.toString(16).padStart(2, "0")).join("");
  if (actual !== asset.sha256) throw new Error(`${asset.name}のSHA-256が公式配布物と一致しません`);
  return bytes;
}

/** 機種とROM種別からIndexedDBで衝突しない保存キーを組み立てる。 */
export function romStorageKey(kind: RomTarget, modelScope: string, suffix = "bytes"): string {
  const scope = kind === "cgrom" ? "shared" : modelScope;
  return `rom:${kind}:${scope}:${suffix}`;
}

/** 利用者が選んだROMと表示名を次回起動用にブラウザ内へ保存する。 */
export async function persistRom(
  store: BrowserBinaryStore,
  modelScope: string,
  kind: RomTarget,
  name: string,
  bytes: Uint8Array,
): Promise<void> {
  await Promise.all([
    store.put(romStorageKey(kind, modelScope), bytes),
    store.put(romStorageKey(kind, modelScope, "name"), new TextEncoder().encode(name)),
  ]);
}
