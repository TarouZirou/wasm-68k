import { decodeKeyMap, defaultKeyMap, encodeKeyMap } from "./keyboard.js";
import type { BrowserBinaryStore } from "./storage.js";

export interface SettingsElements {
  model: HTMLSelectElement;
  volume: HTMLInputElement;
  crt: HTMLInputElement;
  scanline: HTMLInputElement;
  mask: HTMLInputElement;
  curvature: HTMLInputElement;
  displaySize: HTMLSelectElement;
  gamepadIndex: HTMLSelectElement;
  gamepadPort: HTMLSelectElement;
  gamepadDeadzone: HTMLInputElement;
  gamepadButtons: HTMLInputElement;
  neptuneEnabled: HTMLInputElement;
  neptuneGateway: HTMLInputElement;
  neptuneRelay: HTMLInputElement;
  modemEnabled: HTMLInputElement;
  modemRelay: HTMLInputElement;
  joystickKind: HTMLSelectElement;
  autoBootOfficial: HTMLInputElement;
  keymap: HTMLTextAreaElement;
}

/** 現在のUI設定をJSONバイト列へエンコードしてIndexedDBへ直列保存する。 */
export function saveUiSettings(store: BrowserBinaryStore, els: SettingsElements): Promise<void> {
  const bytes = new TextEncoder().encode(JSON.stringify({
    model: els.model.value,
    volume: els.volume.value,
    crt: els.crt.checked,
    scanline: els.scanline.value,
    mask: els.mask.value,
    curvature: els.curvature.value,
    displaySize: els.displaySize.value,
    gamepadIndex: els.gamepadIndex.value,
    gamepadPort: els.gamepadPort.value,
    gamepadDeadzone: els.gamepadDeadzone.value,
    gamepadButtons: els.gamepadButtons.value,
    neptuneEnabled: els.neptuneEnabled.checked,
    neptuneGateway: els.neptuneGateway.checked,
    neptuneRelay: els.neptuneRelay.value,
    modemEnabled: els.modemEnabled.checked,
    modemRelay: els.modemRelay.value,
    joystickKind: els.joystickKind.value,
    autoBootOfficial: els.autoBootOfficial.checked,
  }));
  return store.putSerialized("settings", bytes);
}

/** IndexedDBに保存済みのUI設定とキーマップを復元し、有効なキーマップを返す。 */
export async function restoreUiSettings(
  store: BrowserBinaryStore,
  els: SettingsElements,
): Promise<Record<string, number>> {
  const bytes = await store.get("settings").catch(() => undefined);
  if (bytes) {
    try {
      const s = JSON.parse(new TextDecoder().decode(bytes)) as Partial<Record<string, unknown>>;
      if (["x68000", "xvi", "x68030"].includes(String(s.model))) els.model.value = String(s.model);
      restoreRange(els.volume, s.volume);
      if (typeof s.crt === "boolean") els.crt.checked = s.crt;
      restoreRange(els.scanline, s.scanline);
      restoreRange(els.mask, s.mask);
      restoreRange(els.curvature, s.curvature);
      if (["native", "auto", "768x512"].includes(String(s.displaySize))) els.displaySize.value = String(s.displaySize);
      if (["auto", "0", "1", "2", "3"].includes(String(s.gamepadIndex))) els.gamepadIndex.value = String(s.gamepadIndex);
      if (["0", "1"].includes(String(s.gamepadPort))) els.gamepadPort.value = String(s.gamepadPort);
      restoreRange(els.gamepadDeadzone, s.gamepadDeadzone);
      if (typeof s.gamepadButtons === "string") els.gamepadButtons.value = s.gamepadButtons;
      if (typeof s.neptuneEnabled === "boolean") els.neptuneEnabled.checked = s.neptuneEnabled;
      if (typeof s.neptuneGateway === "boolean") els.neptuneGateway.checked = s.neptuneGateway;
      if (typeof s.neptuneRelay === "string") els.neptuneRelay.value = s.neptuneRelay;
      if (typeof s.modemEnabled === "boolean") els.modemEnabled.checked = s.modemEnabled;
      if (typeof s.modemRelay === "string") els.modemRelay.value = s.modemRelay;
      if (["standard", "6button", "cyberstick"].includes(String(s.joystickKind))) {
        els.joystickKind.value = String(s.joystickKind);
      }
      if (typeof s.autoBootOfficial === "boolean") {
        els.autoBootOfficial.checked = s.autoBootOfficial;
      }
    } catch (error) {
      console.warn("破損した保存設定を無視しました", error);
    }
  }

  let keyMap: Record<string, number> = { ...defaultKeyMap };
  const savedMap = await store.get("keymap").catch(() => undefined);
  if (savedMap) {
    try {
      const candidate = JSON.parse(new TextDecoder().decode(savedMap)) as unknown;
      const restored = decodeKeyMap(candidate);
      keyMap = restored.keyMap;
      if (restored.migrated) await store.put("keymap", encodeKeyMap(keyMap));
    } catch (error) {
      console.warn("破損したキーマップを無視しました", error);
    }
  }
  els.keymap.value = JSON.stringify(keyMap, null, 2);
  return keyMap;
}

function restoreRange(input: HTMLInputElement, value: unknown): void {
  if (typeof value !== "string" || !Number.isFinite(Number(value))) return;
  const numeric = Number(value);
  if (numeric >= Number(input.min) && numeric <= Number(input.max)) input.value = value;
}
