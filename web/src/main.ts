import init, { WebX68k } from "./wasm/x68k_wasm.js";
import {
  fetchVerifiedSharpAsset,
  human302,
  persistRom,
  romStorageKey,
  sharpAssets,
  type RomTarget,
} from "./assets.js";
import { createDiagnosticHdf, createDiagnosticIpl, createDiagnosticXdf } from "./diagnostic.js";
import { GamepadController } from "./gamepad.js";
import {
  defaultKeyMap,
  encodeKeyMap,
  isKeyMap,
  PressedKeyState,
} from "./keyboard.js";
import { MidiParser } from "./midi.js";
import { ModemBridge, NeptuneBridge } from "./network.js";
import { restoreUiSettings, saveUiSettings, type SettingsElements } from "./settings.js";
import { BrowserBinaryStore } from "./storage.js";

type LoadTarget = RomTarget | `fdd${0 | 1 | 2 | 3}` | "hdd0" | "state";

// wasm-pack生成物がエディタ上で一世代古くても、Rust側の安定公開APIを型として保持する。
type Emulator = Omit<WebX68k, "frame"> & {
  frame(timestamp: number): boolean;
  frame_number(): bigint;
  screen_width(): number;
  screen_height(): number;
  sram_revision(): bigint;
  set_volume(volume: number): void;
  load_builtin_scsi_rom(): void;
  set_joystick_kind(port: number, kind: string): void;
  set_neptune_enabled(enabled: boolean): void;
  set_virtual_gateway_enabled(enabled: boolean): void;
  neptune_mac(): string;
  drain_ethernet_tx(): Uint8Array[];
  push_ethernet_rx(frame: Uint8Array): boolean;
  neptune_tx_packets(): bigint;
  neptune_rx_packets(): bigint;
  set_modem_enabled(enabled: boolean): void;
  set_modem_carrier(connected: boolean): void;
  modem_online(): boolean;
  drain_serial_tx(): Uint8Array;
  push_serial_rx(bytes: Uint8Array): void;
  drain_modem_events(): string[];
  drain_printer(): Uint8Array;
  printer_buffered_len(): number;
};

/** 必須のDOM要素をIDで取得し、期待する要素型として返す。 */
const $ = <T extends HTMLElement>(id: string): T => {
  const element = document.getElementById(id);
  if (!element) throw new Error(`required element #${id} not found`);
  return element as T;
};

/** ブラウザのマウスボタン番号をX68000 SCCのボタン順へ変換する。 */
function x68kMouseButton(button: number): number | undefined {
  if (button === 0) return 0;
  if (button === 2) return 1;
  if (button === 1) return 2;
  return undefined;
}

// --- DOM参照キャッシュ ---
const canvas = $<HTMLCanvasElement>("screen");
const screenViewport = $<HTMLDivElement>("screen-viewport");
const status = $<HTMLParagraphElement>("status");
const backend = $<HTMLSpanElement>("backend");
const model = $<HTMLSelectElement>("model");
const picker = $<HTMLInputElement>("file-picker");
const pauseButton = $<HTMLButtonElement>("pause");
const displaySizeSelect = $<HTMLSelectElement>("display-size");
const volumeInput = $<HTMLInputElement>("volume");
const crtInput = $<HTMLInputElement>("crt");
const scanlineInput = $<HTMLInputElement>("scanline");
const maskInput = $<HTMLInputElement>("mask");
const curvatureInput = $<HTMLInputElement>("curvature");
const writeProtectInput = $<HTMLInputElement>("write-protect");
const gamepadIndexSelect = $<HTMLSelectElement>("gamepad-index");
const gamepadPortSelect = $<HTMLSelectElement>("gamepad-port");
const gamepadDeadzoneInput = $<HTMLInputElement>("gamepad-deadzone");
const gamepadButtonsInput = $<HTMLInputElement>("gamepad-buttons");
const gamepadStatusSpan = $<HTMLSpanElement>("gamepad-status");
const stateSlotSelect = $<HTMLSelectElement>("state-slot");
const neptuneEnabledInput = $<HTMLInputElement>("neptune-enabled");
const neptuneGatewayInput = $<HTMLInputElement>("neptune-gateway");
const neptuneRelayInput = $<HTMLInputElement>("neptune-relay");
const neptuneConnectButton = $<HTMLButtonElement>("neptune-connect");
const neptuneStatusSpan = $<HTMLSpanElement>("neptune-status");
const neptuneMacSpan = $<HTMLSpanElement>("neptune-mac");
const neptunePacketsSpan = $<HTMLSpanElement>("neptune-packets");
const modemEnabledInput = $<HTMLInputElement>("modem-enabled");
const modemRelayInput = $<HTMLInputElement>("modem-relay");
const modemStatusSpan = $<HTMLSpanElement>("modem-status");
const joystickKindSelect = $<HTMLSelectElement>("joystick-kind");
const autoBootOfficialInput = $<HTMLInputElement>("auto-boot-official");
const printerBytesSpan = $<HTMLSpanElement>("printer-bytes");
const settingsElements: SettingsElements = {
  model,
  volume: volumeInput,
  crt: crtInput,
  scanline: scanlineInput,
  mask: maskInput,
  curvature: curvatureInput,
  displaySize: displaySizeSelect,
  gamepadIndex: gamepadIndexSelect,
  gamepadPort: gamepadPortSelect,
  gamepadDeadzone: gamepadDeadzoneInput,
  gamepadButtons: gamepadButtonsInput,
  neptuneEnabled: neptuneEnabledInput,
  neptuneGateway: neptuneGatewayInput,
  neptuneRelay: neptuneRelayInput,
  modemEnabled: modemEnabledInput,
  modemRelay: modemRelayInput,
  joystickKind: joystickKindSelect,
  autoBootOfficial: autoBootOfficialInput,
  keymap: $<HTMLTextAreaElement>("keymap"),
};

// --- アプリケーション状態 ---
const autoPauseAfterFirstFrame = new URLSearchParams(location.search).get("autopause") === "1";
const pressedKeys = new PressedKeyState();
const pressedMouseButtons = new Set<number>();
const mountedNames = new Map<LoadTarget, string>();
const browserStore = new BrowserBinaryStore("wasm-68k", "data");
const gamepadController = new GamepadController();
const midiParser = new MidiParser();

let keyMap: Record<string, number> = { ...defaultKeyMap };
let emulator: Emulator;
let emulatorReady = false;
let loadTarget: LoadTarget = "ipl";
let audioContext: AudioContext | undefined;
let audioNode: AudioWorkletNode | undefined;
let gainNode: GainNode | undefined;
let audioEnabled = false;
let midiOutput: MIDIOutput | undefined;
let activeModel = "x68000";
let uiFrames = 0;
let lastScreenWidth = 0;
let lastScreenHeight = 0;
let lastSavedSramRevision = -1n;
let lastGamepadStatus = "未接続";
let lastPacketLabel = "0/0";
let lastPrinterBytes = 0;
let connectedGamepadCount = 0;
let assetLoadInProgress = false;
let createEmulatorChain: Promise<void> = Promise.resolve();

const neptuneBridge = new NeptuneBridge((text) => {
  neptuneStatusSpan.textContent = text;
  neptuneConnectButton.textContent = neptuneBridge.active ? "LAN切断" : "LAN接続";
});
const modemBridge = new ModemBridge(
  (text) => { modemStatusSpan.textContent = text; },
  () => modemRelayInput.value,
);

/** ステータスバーへメッセージを表示する。 */
function message(text: string, error = false): void {
  status.textContent = text;
  status.classList.toggle("error", error);
}

/** 発生したエラーをコンソールとステータスバーへ出力する。 */
function showError(error: unknown): void {
  console.error(error);
  message(String(error), true);
}

/** 公式IPLとHuman68k媒体を取得・検証し、FDDから起動する。 */
async function bootOfficialHuman68k(): Promise<void> {
  if (!emulatorReady) return;
  const button = $<HTMLButtonElement>("official-software");
  const wasPaused = emulator.is_paused();
  let started = false;
  button.disabled = true;
  assetLoadInProgress = true;
  resetAudioBuffer();
  // 25MHzプロファイルのframe実行がfetch/hash検証のPromiseを飢餓させないよう一時停止する。
  emulator.set_paused(true);
  message("Sharp公式IPL・Human68k 3.02を検証しています…");
  try {
    const selected = model.value as keyof typeof sharpAssets;
    const [ipl, disk] = await Promise.all([
      fetchVerifiedSharpAsset(sharpAssets[selected].ipl),
      fetchVerifiedSharpAsset(human302),
    ]);
    message("公式配布物のhash検証が完了しました。媒体を接続しています…");
    if (mountedNames.has("fdd0")) ejectMounted("fdd0");
    emulator.mount_media("floppy", 0, "xdf", disk, true);
    mountedNames.set("fdd0", human302.name);
    $<HTMLSpanElement>("fdd0-name").textContent = human302.name;
    writeProtectInput.checked = true;
    message("公式媒体を接続しました。IPLをリセットしています…");
    emulator.load_rom("ipl", ipl);
    await persistRom(browserStore, activeModel, "ipl", sharpAssets[selected].ipl.name, ipl);
    emulator.set_paused(autoPauseAfterFirstFrame);
    pauseButton.textContent = autoPauseAfterFirstFrame ? "再開" : "一時停止";
    started = true;
    canvas.dataset.machineFrame = "0";
    $<HTMLSpanElement>("ipl-name").textContent = sharpAssets[selected].ipl.name;
    const cgromLoaded = $<HTMLSpanElement>("cgrom-name").textContent !== "未読込";
    $<HTMLParagraphElement>("cgrom-hint").hidden = cgromLoaded;
    message(
      `Sharp公式IPLとHuman68k 3.02を起動しました（書込保護・非商用許諾${
        cgromLoaded ? "" : "・内蔵東雲CGROM適用"
      }）`,
    );
  } finally {
    if (!started) emulator.set_paused(wasPaused);
    assetLoadInProgress = false;
    button.disabled = false;
  }
}

/** 機種切替の非同期初期化を直列化し、Wasmインスタンス破棄と再生成の競合を防ぐ。 */
function scheduleCreateEmulator(): Promise<void> {
  const next = createEmulatorChain.catch(() => undefined).then(() => createEmulator());
  createEmulatorChain = next;
  return next;
}

/** Wasmエミュレータインスタンスを生成し、保存ROM・SRAM・拡張機器設定を反映する。 */
async function createEmulator(): Promise<void> {
  emulatorReady = false;
  resetAudioBuffer();
  modemBridge.disconnect();
  canvas.dataset.emulatorReady = "false";
  backend.textContent = "初期化中…";
  if (emulator) {
    releaseTransientInputs();
    const sramRev = emulator.sram_revision();
    if (sramRev !== lastSavedSramRevision) {
      await browserStore.put(`sram:${activeModel}`, emulator.export_sram()).catch(console.warn);
      lastSavedSramRevision = sramRev;
    }
    emulator.free();
  }
  mountedNames.clear();
  for (const drive of ["fdd0", "fdd1", "fdd2", "fdd3", "hdd0"] as const) {
    $<HTMLSpanElement>(`${drive}-name`).textContent = "空";
  }
  activeModel = model.value;
  lastScreenWidth = 0;
  lastScreenHeight = 0;
  emulator = await WebX68k.create(canvas, model.value) as Emulator;
  $<HTMLSpanElement>("ipl-name").textContent = "未読込";
  $<HTMLSpanElement>("cgrom-name").textContent = "未読込";
  $<HTMLSpanElement>("scsi-name").textContent = "未読込";
  $<HTMLParagraphElement>("cgrom-hint").hidden = false;
  pauseButton.textContent = "一時停止";
  const savedSram = await browserStore.get(`sram:${activeModel}`).catch(() => undefined);
  if (savedSram) {
    try {
      emulator.load_sram(savedSram);
    } catch (error) {
      console.warn("破損した保存SRAMを無視しました", error);
    }
  }
  lastSavedSramRevision = emulator.sram_revision();
  const restoredRoms = await restoreRoms();
  if (audioEnabled) emulator.set_audio_enabled(true);
  if (midiOutput) emulator.set_midi_enabled(true);
  applyExpansionOptions();
  neptuneMacSpan.textContent = emulator.neptune_mac();
  backend.textContent = `${emulator.model_name()} · ${emulator.backend_name()}`;
  emulatorReady = true;
  canvas.dataset.emulatorReady = "true";
  emulator.set_volume(Number(volumeInput.value));
  updateVideoOptions();
  fitCanvas();
  message(restoredRoms.length
    ? `保存ROMを復元しました: ${restoredRoms.join(" / ")}`
    : "準備完了。IPLを読み込むか、内蔵の診断IPLを起動してください。");
}

/** UI上の拡張機器設定（Neptune-X / モデム / ジョイスティック種別）をコアへ同期する。 */
function applyExpansionOptions(): void {
  if (!emulator) return;
  emulator.set_neptune_enabled(neptuneEnabledInput.checked);
  emulator.set_virtual_gateway_enabled(neptuneGatewayInput.checked);
  emulator.set_modem_enabled(modemEnabledInput.checked);
  emulator.set_joystick_kind(0, joystickKindSelect.value);
}

/** 論理解像度と表示領域から整数倍率を選び、1論理ピクセルを崩さず表示する。 */
function fitCanvas(): void {
  if (!emulator || !emulatorReady) return;
  const mode = displaySizeSelect.value;
  const nativeWidth = Math.max(1, emulator.screen_width());
  const nativeHeight = Math.max(1, emulator.screen_height());
  let cssWidth = nativeWidth;
  let cssHeight = nativeHeight;
  if (mode === "768x512") {
    cssWidth = 768;
    cssHeight = 512;
  } else if (mode === "auto") {
    const scale = Math.max(1, Math.floor(screenViewport.clientWidth / nativeWidth));
    cssWidth = nativeWidth * scale;
    cssHeight = nativeHeight * scale;
  }
  canvas.style.width = `${cssWidth}px`;
  canvas.style.height = `${cssHeight}px`;
  // CRT効果が無効のときはCSS pixelated拡大に任せ、GPUサーフェスを論理解像度に保つ。
  let width: number;
  let height: number;
  if (crtInput.checked) {
    const dpr = window.devicePixelRatio || 1;
    width = Math.max(1, Math.round(cssWidth * dpr));
    height = Math.max(1, Math.round(cssHeight * dpr));
  } else if (mode === "768x512") {
    width = 768;
    height = 512;
  } else {
    width = nativeWidth;
    height = nativeHeight;
  }
  if (canvas.width !== width || canvas.height !== height) {
    canvas.width = width;
    canvas.height = height;
    emulator.resize(width, height);
  }
}

/** CRT表示設定をコア・レンダラへ反映する。 */
function updateVideoOptions(): void {
  if (!emulatorReady) return;
  emulator.set_video_options(
    crtInput.checked,
    Number(scanlineInput.value),
    Number(maskInput.value),
    Number(curvatureInput.value),
  );
}

/** ファイル名から小文字の拡張子を取り出す。 */
function extension(name: string): string {
  return name.toLowerCase().split(".").pop() ?? "";
}

/** ユーザー指定ファイルを対象スロット（ROM / 媒体 / 保存状態）へ読み込む。 */
async function loadFile(file: File, target: LoadTarget): Promise<void> {
  if (!emulatorReady) return;
  const bytes = new Uint8Array(await file.arrayBuffer());
  if (!emulatorReady) return;
  if (target === "state") {
    resetAudioBuffer();
    emulator.load_state(bytes);
    fitCanvas();
    message(`保存状態を復元しました: ${file.name}`);
    return;
  }
  if (target === "ipl" || target === "cgrom" || target === "scsi") {
    emulator.load_rom(target, bytes);
    $<HTMLSpanElement>(`${target}-name`).textContent = file.name;
    if (target === "cgrom") $<HTMLParagraphElement>("cgrom-hint").hidden = true;
    await persistRom(browserStore, activeModel, target, file.name, bytes);
    message(`${target.toUpperCase()}を読み込み、次回用に保存しました: ${file.name}`);
    return;
  }
  const isHdd = target === "hdd0";
  const drive = isHdd ? 0 : Number(target.at(-1));
  const suffix = extension(file.name);
  const format = isHdd ? "hdf" : suffix === "2hd" ? "xdf" : suffix;
  if (isHdd && $<HTMLSpanElement>("scsi-name").textContent === "未読込") {
    emulator.load_builtin_scsi_rom();
    $<HTMLSpanElement>("scsi-name").textContent = "内蔵互換SCSI ROM";
  }
  emulator.mount_media(
    isHdd ? "hard-disk" : "floppy",
    drive,
    format,
    bytes,
    writeProtectInput.checked,
  );
  $<HTMLSpanElement>(`${target}-name`).textContent = file.name;
  mountedNames.set(target, file.name);
  message(`${target.toUpperCase()}へ挿入しました: ${file.name}`);
}

/** UI上の読込先をコアAPIの媒体種別とドライブ番号へ変換する。 */
function mediaTarget(target: LoadTarget): { kind: "floppy" | "hard-disk"; drive: number } {
  if (target === "hdd0") return { kind: "hard-disk", drive: 0 };
  if (target.startsWith("fdd")) return { kind: "floppy", drive: Number(target.at(-1)) };
  throw new Error(`${target} is not a media drive`);
}

/** 装着中の変更済み媒体イメージをダウンロード書き出しする。 */
function exportMounted(target: LoadTarget): void {
  if (!emulatorReady) return;
  const { kind, drive } = mediaTarget(target);
  const bytes = emulator.export_media(kind, drive);
  const original = mountedNames.get(target) ?? `${target}.img`;
  download(`changed-${original}`, bytes);
  message(`${target.toUpperCase()}の変更媒体を書き出しました`);
}

/** 装着中の媒体を排出する（自動ダウンロードは行わない）。 */
function ejectMounted(target: LoadTarget): void {
  if (!emulatorReady) return;
  const { kind, drive } = mediaTarget(target);
  emulator.eject_media(kind, drive);
  mountedNames.delete(target);
  $<HTMLSpanElement>(`${target}-name`).textContent = "空";
  message(`${target.toUpperCase()}を排出しました（自動書出しなし）`);
}

/** D&Dされたファイル名から装着先スロットを推定する。 */
function inferTarget(file: File): LoadTarget {
  const lower = file.name.toLowerCase();
  if (lower.includes("cgrom")) return "cgrom";
  if (lower.includes("scsi")) return "scsi";
  if (lower.includes("ipl") || lower.endsWith(".rom")) return "ipl";
  if (lower.endsWith(".hdf")) return "hdd0";
  if (lower.endsWith(".x68state")) return "state";
  for (const drive of [0, 1, 2, 3] as const) {
    if ($<HTMLSpanElement>(`fdd${drive}-name`).textContent === "空") return `fdd${drive}`;
  }
  return "fdd0";
}

/** Web Audio (AudioWorklet) を開始し、PCM出力を有効化する。 */
async function startAudio(): Promise<void> {
  if (!emulatorReady) return;
  if (!audioContext) {
    audioContext = new AudioContext({ sampleRate: 48_000, latencyHint: "interactive" });
    await audioContext.audioWorklet.addModule(`${import.meta.env.BASE_URL}audio-worklet.js`);
    audioNode = new AudioWorkletNode(audioContext, "x68k-audio", { outputChannelCount: [2] });
    gainNode = audioContext.createGain();
    gainNode.gain.value = 1;
    audioNode.connect(gainNode).connect(audioContext.destination);
  }
  await audioContext.resume();
  audioEnabled = true;
  if (emulatorReady) emulator.set_audio_enabled(true);
  $<HTMLButtonElement>("audio").textContent = "音声有効";
}

/** AudioWorkletのリングバッファを破棄する。 */
function resetAudioBuffer(): void {
  audioNode?.port.postMessage({ type: "reset" });
}

/** Web MIDI APIの出力ポートを有効化する。 */
async function enableMidi(): Promise<void> {
  if (!emulatorReady) return;
  if (!("requestMIDIAccess" in navigator)) throw new Error("Web MIDIはこのブラウザで利用できません");
  const access = await navigator.requestMIDIAccess({ sysex: false });
  midiOutput = access.outputs.values().next().value;
  if (!midiOutput) throw new Error("MIDI出力が見つかりません");
  if (emulatorReady) emulator.set_midi_enabled(true);
  $<HTMLButtonElement>("midi").textContent = midiOutput.name ?? "MIDI有効";
}

/** 接続中のゲームパッド数を最新値へ同期する。 */
function refreshGamepadCount(): void {
  if (!("getGamepads" in navigator)) {
    connectedGamepadCount = 0;
    return;
  }
  let count = 0;
  for (const pad of navigator.getGamepads()) {
    if (pad) count += 1;
  }
  connectedGamepadCount = count;
  if (count === 0) {
    releaseGamepad();
    if (lastGamepadStatus !== "未接続") {
      lastGamepadStatus = "未接続";
      gamepadStatusSpan.textContent = "未接続";
    }
  }
}

/** ゲームパッド入力をポーリングしてPPIへ配送する。 */
function pollGamepad(): void {
  if (connectedGamepadCount === 0 || !("getGamepads" in navigator)) return;
  const pads = navigator.getGamepads();
  const connected = gamepadController.poll(pads, {
    index: gamepadIndexSelect.value,
    port: Number(gamepadPortSelect.value),
    deadzone: Number(gamepadDeadzoneInput.value),
    buttons: gamepadButtonsInput.value,
  }, emulator);
  const label = connected ?? "未接続";
  if (label !== lastGamepadStatus) {
    lastGamepadStatus = label;
    gamepadStatusSpan.textContent = label;
  }
}

/** 押下中のゲームパッド入力をすべて解放する。 */
function releaseGamepad(): void {
  gamepadController.release(emulatorReady ? emulator : undefined);
}

/** バイト列または文字列をブラウザからファイルとしてダウンロードする。 */
function download(name: string, bytes: string | Uint8Array, type = "application/octet-stream"): void {
  let part: BlobPart;
  if (typeof bytes === "string") {
    part = bytes;
  } else {
    const copy = new Uint8Array(bytes.byteLength);
    copy.set(bytes);
    part = copy.buffer;
  }
  const link = document.createElement("a");
  link.href = URL.createObjectURL(new Blob([part], { type }));
  link.download = name;
  link.click();
  setTimeout(() => URL.revokeObjectURL(link.href), 0);
}

/** IndexedDBに保存済みのROMを復元する。 */
async function restoreRoms(): Promise<string[]> {
  const restored: string[] = [];
  for (const kind of ["cgrom", "scsi", "ipl"] as const) {
    const bytes = await browserStore.get(romStorageKey(kind, activeModel)).catch(() => undefined);
    if (!bytes) continue;
    try {
      emulator.load_rom(kind, bytes);
      const savedName = await browserStore.get(romStorageKey(kind, activeModel, "name")).catch(() => undefined);
      const name = savedName ? new TextDecoder().decode(savedName) : `${kind.toUpperCase()}（保存済み）`;
      $<HTMLSpanElement>(`${kind}-name`).textContent = name;
      if (kind === "cgrom") $<HTMLParagraphElement>("cgrom-hint").hidden = true;
      restored.push(name);
    } catch (error) {
      console.warn(`${kind}の保存ROMを復元できませんでした`, error);
    }
  }
  return restored;
}

/** 保存済みの全ROMをIndexedDBから削除する。 */
async function clearPersistedRoms(): Promise<void> {
  const keys = [romStorageKey("cgrom", activeModel), romStorageKey("cgrom", activeModel, "name")];
  for (const profile of ["x68000", "xvi", "x68030"]) {
    for (const kind of ["ipl", "scsi"] as const) {
      keys.push(romStorageKey(kind, profile), romStorageKey(kind, profile, "name"));
    }
  }
  await Promise.all(keys.map((key) => browserStore.delete(key)));
  message("保存IPL/SCSI ROMと共通CGROMをすべて消去しました（現在の実行中ROMは次の機種切替まで有効です）");
}

/** UI設定をIndexedDBへ直列保存する。 */
function saveSettings(): Promise<void> {
  return saveUiSettings(browserStore, settingsElements);
}

/** 保存済みのUI設定とキーマップを復元する。 */
async function restoreSettings(): Promise<void> {
  keyMap = await restoreUiSettings(browserStore, settingsElements);
}

/** ブラウザのkeydownをX68000スキャンコードへ変換して押下を通知する。 */
function keyDown(event: KeyboardEvent): void {
  if (!emulatorReady || document.activeElement !== canvas) return;
  const scancode = pressedKeys.press(event.code, keyMap);
  if (scancode === undefined) return;
  event.preventDefault();
  emulator.set_key(scancode, true);
}

/** ブラウザのkeyupをX68000スキャンコードへ変換して解放を通知する。 */
function keyUp(event: KeyboardEvent): void {
  const released = pressedKeys.release(event.code);
  if (released === undefined) return;
  event.preventDefault();
  if (emulatorReady && released.sendBreak) emulator.set_key(released.scancode, false);
}

/** 押下中の全キーボード入力を解放する。 */
function releaseAllKeys(): void {
  const scancodes = pressedKeys.drain();
  if (emulatorReady) for (const scancode of scancodes) emulator.set_key(scancode, false);
}

/** フォーカス喪失・非表示時に一時入力をすべて解放する。 */
function releaseTransientInputs(): void {
  releaseAllKeys();
  if (emulatorReady) {
    for (const button of pressedMouseButtons) emulator.set_mouse_button(button, false);
  }
  pressedMouseButtons.clear();
  releaseGamepad();
}

/** 全UIコントロールとイベントハンドラを接続する。 */
function wireUi(): void {
  new ResizeObserver(fitCanvas).observe(screenViewport);
  window.addEventListener("gamepadconnected", refreshGamepadCount);
  window.addEventListener("gamepaddisconnected", refreshGamepadCount);
  refreshGamepadCount();

  model.addEventListener("change", () => {
    void saveSettings().catch(console.warn);
    void scheduleCreateEmulator().catch(showError);
  });
  $<HTMLButtonElement>("reset").onclick = () => {
    if (!emulatorReady) return;
    resetAudioBuffer();
    emulator.reset();
    message("リセットしました");
  };
  $<HTMLButtonElement>("diagnostic-rom").onclick = () => {
    if (!emulatorReady) return;
    resetAudioBuffer();
    if (mountedNames.has("fdd0")) ejectMounted("fdd0");
    if (mountedNames.has("hdd0")) ejectMounted("hdd0");
    emulator.mount_media("floppy", 0, "xdf", createDiagnosticXdf(), true);
    emulator.mount_media("hard-disk", 0, "hdf", createDiagnosticHdf(), true);
    mountedNames.set("fdd0", "builtin-diagnostic.xdf");
    mountedNames.set("hdd0", "builtin-diagnostic.hdf");
    $<HTMLSpanElement>("fdd0-name").textContent = "builtin-diagnostic.xdf";
    $<HTMLSpanElement>("hdd0-name").textContent = "builtin-diagnostic.hdf";
    if (autoPauseAfterFirstFrame) {
      emulator.set_paused(false);
      pauseButton.textContent = "一時停止";
    }
    emulator.load_rom("ipl", createDiagnosticIpl(model.value as "x68000" | "xvi" | "x68030"));
    canvas.dataset.machineFrame = "0";
    $<HTMLSpanElement>("ipl-name").textContent = "合成診断IPL";
    message("再配布可能な合成診断IPL・XDFを起動しました");
  };
  $<HTMLButtonElement>("official-software").onclick = () => void bootOfficialHuman68k().catch(showError);
  autoBootOfficialInput.onchange = () => void saveSettings().catch(console.warn);
  $<HTMLButtonElement>("builtin-scsi").onclick = () => {
    if (!emulatorReady) return;
    try {
      emulator.load_builtin_scsi_rom();
      $<HTMLSpanElement>("scsi-name").textContent = "内蔵互換SCSI ROM";
      message("内蔵のクリーンルーム互換SCSI ROMを読み込みました");
    } catch (error) { showError(error); }
  };
  pauseButton.onclick = () => {
    if (!emulatorReady) return;
    emulator.set_paused(!emulator.is_paused());
    if (emulator.is_paused()) resetAudioBuffer();
    pauseButton.textContent = emulator.is_paused() ? "再開" : "一時停止";
  };
  $<HTMLButtonElement>("fullscreen").onclick = () => void canvas.requestFullscreen();

  document.querySelectorAll<HTMLButtonElement>("button[data-load]").forEach((button) => {
    button.onclick = () => {
      loadTarget = button.dataset.load as LoadTarget;
      picker.accept = loadTarget === "hdd0"
        ? ".hdf"
        : loadTarget.startsWith("fdd") ? ".xdf,.dim,.d88,.88d,.2hd" : "";
      picker.click();
    };
  });
  document.querySelectorAll<HTMLButtonElement>("button[data-export]").forEach((button) => {
    button.onclick = () => {
      try { exportMounted(button.dataset.export as LoadTarget); } catch (error) { showError(error); }
    };
  });
  document.querySelectorAll<HTMLButtonElement>("button[data-eject]").forEach((button) => {
    button.onclick = () => {
      try { ejectMounted(button.dataset.eject as LoadTarget); } catch (error) { showError(error); }
    };
  });
  picker.onchange = () => {
    const file = picker.files?.[0];
    if (file) void loadFile(file, loadTarget).catch(showError);
    picker.value = "";
  };

  for (const eventName of ["dragenter", "dragover"]) canvas.addEventListener(eventName, (event) => { event.preventDefault(); canvas.classList.add("drop"); });
  for (const eventName of ["dragleave", "drop"]) canvas.addEventListener(eventName, (event) => { event.preventDefault(); canvas.classList.remove("drop"); });
  canvas.addEventListener("drop", (event) => {
    const files = [...(event.dataTransfer?.files ?? [])];
    void files.reduce((promise, file) => promise.then(() => loadFile(file, inferTarget(file))), Promise.resolve()).catch(showError);
  });

  canvas.addEventListener("mousemove", (event) => {
    if (emulatorReady && document.pointerLockElement === canvas) {
      emulator.set_mouse_delta(event.movementX, event.movementY);
    }
  });
  canvas.addEventListener("mousedown", (event) => {
    canvas.focus();
    if (!emulatorReady) return;
    const button = x68kMouseButton(event.button);
    if (button === undefined) return;
    pressedMouseButtons.add(button);
    emulator.set_mouse_button(button, true);
  });
  window.addEventListener("mouseup", (event) => {
    const button = x68kMouseButton(event.button);
    if (button === undefined || !pressedMouseButtons.delete(button)) return;
    if (emulatorReady) emulator.set_mouse_button(button, false);
  });
  canvas.addEventListener("contextmenu", (event) => event.preventDefault());
  canvas.addEventListener("dblclick", () => void canvas.requestPointerLock());
  window.addEventListener("keydown", keyDown);
  window.addEventListener("keyup", keyUp);
  window.addEventListener("blur", releaseTransientInputs);
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "hidden") {
      releaseTransientInputs();
      resetAudioBuffer();
    }
  });

  $<HTMLButtonElement>("audio").onclick = () => void startAudio().catch(showError);
  $<HTMLButtonElement>("midi").onclick = () => void enableMidi().catch(showError);
  volumeInput.oninput = () => {
    if (emulatorReady) emulator.set_volume(Number(volumeInput.value));
    void saveSettings().catch(console.warn);
  };
  crtInput.oninput = () => {
    updateVideoOptions();
    fitCanvas();
    void saveSettings().catch(console.warn);
  };
  for (const input of [scanlineInput, maskInput, curvatureInput]) {
    input.oninput = () => {
      updateVideoOptions();
      void saveSettings().catch(console.warn);
    };
  }
  displaySizeSelect.onchange = () => {
    fitCanvas();
    void saveSettings().catch(console.warn);
  };

  // --- 拡張機器 UI ---
  const syncExpansions = () => {
    if (emulatorReady) applyExpansionOptions();
    void saveSettings().catch(console.warn);
  };
  neptuneEnabledInput.onchange = () => {
    if (!neptuneEnabledInput.checked) neptuneBridge.disconnect();
    syncExpansions();
  };
  neptuneGatewayInput.onchange = syncExpansions;
  neptuneRelayInput.onchange = () => void saveSettings().catch(console.warn);
  neptuneConnectButton.onclick = () => {
    if (neptuneBridge.active) {
      neptuneBridge.disconnect();
      return;
    }
    if (!neptuneEnabledInput.checked) {
      neptuneEnabledInput.checked = true;
      if (emulatorReady) applyExpansionOptions();
    }
    neptuneBridge.connect(neptuneRelayInput.value, () => (emulatorReady ? emulator : undefined));
    void saveSettings().catch(console.warn);
  };
  modemEnabledInput.onchange = () => {
    if (!modemEnabledInput.checked) modemBridge.disconnect();
    syncExpansions();
  };
  modemRelayInput.onchange = () => void saveSettings().catch(console.warn);
  joystickKindSelect.onchange = syncExpansions;
  $<HTMLButtonElement>("export-printer").onclick = () => {
    if (!emulatorReady) return;
    const bytes = emulator.drain_printer();
    if (!bytes.length) {
      message("プリンタ出力バッファは空です");
      return;
    }
    download("x68k-printer.prn", bytes);
    lastPrinterBytes = 0;
    printerBytesSpan.textContent = "0 B";
    message(`プリンタ出力を書き出しました (${bytes.length} B)`);
  };

  const updateGamepadSettings = () => {
    releaseGamepad();
    void saveSettings().catch(console.warn);
  };
  for (const select of [gamepadIndexSelect, gamepadPortSelect]) select.onchange = updateGamepadSettings;
  for (const input of [gamepadDeadzoneInput, gamepadButtonsInput]) input.oninput = updateGamepadSettings;

  $<HTMLButtonElement>("clear-roms").onclick = () => void clearPersistedRoms().catch(showError);
  $<HTMLButtonElement>("apply-keymap").onclick = () => {
    try {
      const value = JSON.parse($<HTMLTextAreaElement>("keymap").value) as Record<string, number>;
      if (!isKeyMap(value)) throw new Error("キーマップはキー名と0〜127の整数scancodeで指定してください");
      releaseAllKeys();
      keyMap = value;
      void browserStore.put("keymap", encodeKeyMap(value)).then(() => message("キーマップを保存しました")).catch(showError);
    } catch (error) { showError(error); }
  };
  $<HTMLButtonElement>("reset-keymap").onclick = () => {
    releaseAllKeys();
    keyMap = { ...defaultKeyMap };
    $<HTMLTextAreaElement>("keymap").value = JSON.stringify(keyMap, null, 2);
    void browserStore.put("keymap", encodeKeyMap(keyMap))
      .then(() => message("X68000既定キーマップへ戻しました"))
      .catch(showError);
  };

  const stateSlot = () => stateSlotSelect.value;
  $<HTMLButtonElement>("save-state").onclick = () => {
    if (!emulatorReady) return;
    void browserStore.put(`state:${model.value}:${stateSlot()}`, emulator.save_state())
      .then(() => message(`保存状態スロット${stateSlot()}へ保存しました`))
      .catch(showError);
  };
  $<HTMLButtonElement>("load-state").onclick = () => {
    if (!emulatorReady) return;
    void browserStore.get(`state:${model.value}:${stateSlot()}`).then((state) => {
      if (!state) throw new Error("保存状態がありません");
      if (!emulatorReady) return;
      resetAudioBuffer();
      emulator.load_state(state);
      fitCanvas();
      message(`保存状態スロット${stateSlot()}を復元しました`);
    }).catch(showError);
  };
  $<HTMLButtonElement>("export-state").onclick = () => {
    if (!emulatorReady) return;
    download(`wasm-68k-${model.value}.x68state`, emulator.save_state());
  };
  $<HTMLButtonElement>("import-state").onclick = () => { loadTarget = "state"; picker.accept = ".x68state"; picker.click(); };
  $<HTMLButtonElement>("diagnostics").onclick = () => {
    if (!emulatorReady) return;
    download("wasm-68k-diagnostics.json", emulator.diagnostics(), "application/json");
  };
}

/** ブラウザの描画時刻に合わせてエミュレーション・映像・音声・入力・拡張I/Oを更新する。 */
function animate(timestamp: number): void {
  if (!emulatorReady || assetLoadInProgress || document.hidden) {
    requestAnimationFrame(animate);
    return;
  }
  const advanced = emulator.frame(timestamp);
  if (!advanced) {
    requestAnimationFrame(animate);
    return;
  }
  // 音声は他のDOM更新や拡張I/Oより先にAudioWorkletへ渡し、発音遅延を最小化する。
  if (audioEnabled && audioNode) {
    const samples = emulator.drain_audio();
    if (samples.length) audioNode.port.postMessage(samples, [samples.buffer]);
  }
  const frameNumber = emulator.frame_number();
  canvas.dataset.machineFrame = String(frameNumber);
  const screenWidth = emulator.screen_width();
  const screenHeight = emulator.screen_height();
  if (screenWidth !== lastScreenWidth || screenHeight !== lastScreenHeight) {
    lastScreenWidth = screenWidth;
    lastScreenHeight = screenHeight;
    fitCanvas();
  }
  if (autoPauseAfterFirstFrame && frameNumber >= 1n && !emulator.is_paused()) {
    emulator.set_paused(true);
    resetAudioBuffer();
    pauseButton.textContent = "再開";
  }
  if (connectedGamepadCount > 0) pollGamepad();
  if (midiOutput) {
    const midi = emulator.drain_midi();
    if (midi.length) {
      for (const messageBytes of midiParser.push(midi)) {
        try {
          midiOutput.send(messageBytes);
        } catch (error) {
          console.warn("MIDI output failed", error);
        }
      }
    }
  }
  if (neptuneEnabledInput.checked) {
    neptuneBridge.pump(emulator);
  }
  if (modemEnabledInput.checked) {
    modemBridge.pump(emulator);
  }
  uiFrames += 1;
  if (uiFrames % 30 === 0) {
    if (neptuneEnabledInput.checked) {
      const label = `${emulator.neptune_tx_packets()}/${emulator.neptune_rx_packets()}`;
      if (label !== lastPacketLabel) {
        lastPacketLabel = label;
        neptunePacketsSpan.textContent = label;
      }
    }
    const prnLen = emulator.printer_buffered_len();
    if (prnLen !== lastPrinterBytes) {
      lastPrinterBytes = prnLen;
      printerBytesSpan.textContent = `${prnLen} B`;
    }
  }
  if (uiFrames % 300 === 0) {
    const sramRev = emulator.sram_revision();
    if (sramRev !== lastSavedSramRevision) {
      lastSavedSramRevision = sramRev;
      void browserStore.put(`sram:${activeModel}`, emulator.export_sram()).catch(console.warn);
    }
  }
  requestAnimationFrame(animate);
}

/** アプリケーションを初期化し、実行に必要な各コンポーネントを起動する。 */
async function main(): Promise<void> {
  await init();
  await restoreSettings();
  const requestedModel = new URLSearchParams(location.search).get("model");
  if (requestedModel && ["x68000", "xvi", "x68030"].includes(requestedModel)) {
    model.value = requestedModel;
  }
  wireUi();
  await scheduleCreateEmulator();
  if (autoBootOfficialInput.checked && !autoPauseAfterFirstFrame && $<HTMLSpanElement>("ipl-name").textContent === "未読込") {
    void bootOfficialHuman68k().catch(showError);
  }
  requestAnimationFrame(animate);
}

void main().catch(showError);
