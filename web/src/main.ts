import init, { WebX68k } from "./wasm/x68k_wasm.js";
import { createDiagnosticHdf, createDiagnosticIpl, createDiagnosticXdf } from "./diagnostic.js";
import {
  decodeKeyMap,
  defaultKeyMap,
  encodeKeyMap,
  isKeyMap,
  PressedKeyState,
} from "./keyboard.js";
import { GamepadController } from "./gamepad.js";
import { BrowserBinaryStore } from "./storage.js";

type RomTarget = "ipl" | "cgrom" | "scsi";
type LoadTarget = RomTarget | `fdd${0 | 1 | 2 | 3}` | "hdd0" | "state";
// wasm-pack生成物がエディタ上で一世代古くても、Rust側の安定公開APIを型として
// 保持する。実体の存在はPages E2Eで検証する。
type Emulator = Omit<WebX68k, "frame"> & {
  /** 実機時間の1フレームを進めた場合にtrueを返す。 */
  frame(timestamp: number): boolean;
  /** 起動後に処理したエミュレーションフレーム数を返す。 */
  frame_number(): bigint;
  /** 現在の論理解像度の横幅をピクセル単位で返す。 */
  screen_width(): number;
  /** 現在の論理解像度の縦幅をピクセル単位で返す。 */
  screen_height(): number;
  /** SRAM内容が書き換わるたびに増える世代番号を返す。 */
  sram_revision(): bigint;
  /** Web音声出力へ適用するマスター音量を更新する。 */
  set_volume(volume: number): void;
};

let keyMap: Record<string, number> = { ...defaultKeyMap };
const pressedKeys = new PressedKeyState();
const pressedMouseButtons = new Set<number>();

/** ブラウザのマウスボタン番号をX68000 SCCのボタン順へ変換する。 */
function x68kMouseButton(button: number): number | undefined {
  // Browser: left=0, middle=1, right=2. X68000 packet: left=0, right=1,
  // middle=2. Native frontendと同じ順序へ変換してからSCCへ渡す。
  if (button === 0) return 0;
  if (button === 2) return 1;
  if (button === 1) return 2;
  return undefined;
}

/** 必須のDOM要素をIDで取得し、期待する要素型として返す。 */
const $ = <T extends HTMLElement>(id: string): T => {
  const element = document.getElementById(id);
  if (!element) throw new Error(`required element #${id} not found`);
  return element as T;
};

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
const autoPauseAfterFirstFrame = new URLSearchParams(location.search).get("autopause") === "1";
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
let connectedGamepadCount = 0;
let assetLoadInProgress = false;
let createEmulatorChain: Promise<void> = Promise.resolve();
const mountedNames = new Map<LoadTarget, string>();
const browserStore = new BrowserBinaryStore("wasm-68k", "data");
const gamepadController = new GamepadController();

const sharpAssets = {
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
const human302 = {
  name: "HUMAN302.XDF",
  size: 1_261_568,
  sha256: "bc814dab949f517ec3fb5b5b0e71f2adb468107ae0c431ee92ec38b30b031833",
} as const;

class MidiParser {
  private runningStatus: number | undefined;
  private message: number[] = [];
  private expected = 0;
  private sysex = false;

  /** 入力を処理待ちキューへ追加し、後続処理で利用できるようにする。 */
  push(bytes: Uint8Array): number[][] {
    const complete: number[][] = [];
    for (const byte of bytes) {
      if (byte >= 0xf8) {
        complete.push([byte]);
        continue;
      }
      if (this.sysex) {
        this.message.push(byte);
        if (byte === 0xf7) {
          // Web MIDIはsysex権限を要求しないため、SysExだけ安全に破棄する。
          this.message = [];
          this.sysex = false;
        }
        continue;
      }
      if ((byte & 0x80) !== 0) {
        this.message = [byte];
        this.expected = midiMessageLength(byte);
        this.sysex = byte === 0xf0;
        this.runningStatus = byte < 0xf0 ? byte : undefined;
        if (this.expected === 1) complete.push(this.takeMessage());
        continue;
      }
      if (this.message.length === 0 && this.runningStatus !== undefined) {
        this.message.push(this.runningStatus);
        this.expected = midiMessageLength(this.runningStatus);
      }
      if (this.message.length !== 0) {
        this.message.push(byte);
        if (this.message.length === this.expected) complete.push(this.takeMessage());
      }
    }
    return complete;
  }

  /** 蓄積済みの状態またはデータを取り出し、処理済みとして整理する。 */
  private takeMessage(): number[] {
    const message = this.message;
    this.message = [];
    return message;
  }
}

/** MIDIステータスバイトからメッセージ全体のバイト数を返す。 */
function midiMessageLength(statusByte: number): number {
  if ((statusByte >= 0x80 && statusByte <= 0xbf) ||
      (statusByte >= 0xe0 && statusByte <= 0xef) || statusByte === 0xf2) return 3;
  if ((statusByte >= 0xc0 && statusByte <= 0xdf) || statusByte === 0xf1 || statusByte === 0xf3) return 2;
  return statusByte === 0xf0 ? Number.MAX_SAFE_INTEGER : 1;
}

const midiParser = new MidiParser();

/** 現在の状態や結果を利用者向けの診断情報として提示する。 */
function message(text: string, error = false): void {
  status.textContent = text;
  status.classList.toggle("error", error);
}

/** 対象のメモリまたはレジスタを読み取り、現在値を呼び出し側へ返す。 */
async function fetchVerifiedSharpAsset(asset: { name: string; size: number; sha256: string }): Promise<Uint8Array> {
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

/** 公式IPLとHuman68k媒体を取得・検証し、FDDから起動する。 */
async function bootOfficialHuman68k(): Promise<void> {
  if (!emulatorReady) return;
  const button = $<HTMLButtonElement>("official-software");
  const wasPaused = emulator.is_paused();
  let started = false;
  button.disabled = true;
  assetLoadInProgress = true;
  resetAudioBuffer();
  // 25MHzプロファイルのframe実行がfetch/hash検証のPromiseを飢餓させないよう、
  // 資産の検証中だけコアを停止する。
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
    $<HTMLInputElement>("write-protect").checked = true;
    message("公式媒体を接続しました。IPLをリセットしています…");
    emulator.load_rom("ipl", ipl);
    await persistRom("ipl", sharpAssets[selected].ipl.name, ipl);
    emulator.set_paused(autoPauseAfterFirstFrame);
    $<HTMLButtonElement>("pause").textContent = autoPauseAfterFirstFrame ? "再開" : "一時停止";
    started = true;
    canvas.dataset.machineFrame = "0";
    $<HTMLSpanElement>("ipl-name").textContent = sharpAssets[selected].ipl.name;
    const cgromLoaded = $<HTMLSpanElement>("cgrom-name").textContent !== "未読込";
    $<HTMLParagraphElement>("cgrom-hint").hidden = cgromLoaded;
    message(
      `Sharp公式IPLとHuman68k 3.02を起動しました（書込保護・非商用許諾）${
        cgromLoaded ? "" : "。文字表示にはユーザー所有のCGROMを読み込んでください"
      }`,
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

/** 必要な構成要素を生成し、呼び出し側が利用できる形で返す。 */
async function createEmulator(): Promise<void> {
  // Wasm surface生成のawait中に、破棄済みインスタンスをanimateが呼ばないようにする。
  emulatorReady = false;
  resetAudioBuffer();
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
  // 機種切替ではROMは新しいMachineへ引き継がれないため、表示ラベルも初期化する。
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
    // Fractional stretchは1画素の幅を不均一にする。入る範囲の整数倍だけを使い、
    // 1倍未満になる狭い画面では縮小せずscrollできるようにする。
    const scale = Math.max(1, Math.floor(screenViewport.clientWidth / nativeWidth));
    cssWidth = nativeWidth * scale;
    cssHeight = nativeHeight * scale;
  }
  canvas.style.width = `${cssWidth}px`;
  canvas.style.height = `${cssHeight}px`;
  // CRT効果が無効のときは最近傍整数倍拡大（CSS image-rendering: pixelated）に任せ、
  // GPUサーフェスを論理解像度そのままに保つことでフラグメント処理とVRAM消費を最小化する。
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

/** 指定値を内部状態へ反映し、依存する設定や派生値も更新する。 */
function updateVideoOptions(): void {
  if (!emulatorReady) return;
  emulator.set_video_options(
    crtInput.checked,
    Number(scanlineInput.value),
    Number(maskInput.value),
    Number(curvatureInput.value),
  );
}

/** 入力を解析し、後続処理で利用できる正規化済みの結果を返す。 */
function extension(name: string): string {
  return name.toLowerCase().split(".").pop() ?? "";
}

/** 入力データを検証して読み込み、対応する実行状態へ反映する。 */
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
    await persistRom(target, file.name, bytes);
    message(`${target.toUpperCase()}を読み込み、次回用に保存しました: ${file.name}`);
    return;
  }
  const isHdd = target === "hdd0";
  const drive = isHdd ? 0 : Number(target.at(-1));
  const suffix = extension(file.name);
  const format = isHdd ? "hdf" : suffix === "2hd" ? "xdf" : suffix;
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

/** 現在の状態を外部で扱える形式へ変換して出力する。 */
function exportMounted(target: LoadTarget): void {
  if (!emulatorReady) return;
  const { kind, drive } = mediaTarget(target);
  const bytes = emulator.export_media(kind, drive);
  const original = mountedNames.get(target) ?? `${target}.img`;
  download(`changed-${original}`, bytes);
  message(`${target.toUpperCase()}の変更媒体を書き出しました`);
}

/** 対象を切り離し、保持していた媒体または入出力状態を更新する。 */
function ejectMounted(target: LoadTarget): void {
  if (!emulatorReady) return;
  const { kind, drive } = mediaTarget(target);
  emulator.eject_media(kind, drive);
  mountedNames.delete(target);
  $<HTMLSpanElement>(`${target}-name`).textContent = "空";
  message(`${target.toUpperCase()}を排出しました（自動書出しなし）`);
}

/** 入力を解析し、後続処理で利用できる正規化済みの結果を返す。 */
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

/** 対象機能の実行状態を切り替え、関連リソースを整合させる。 */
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

/** 内部状態をリセットし、関連する周辺機器を起動直後の状態へ戻す。 */
function resetAudioBuffer(): void {
  audioNode?.port.postMessage({ type: "reset" });
}

/** 対象機能の実行状態を切り替え、関連リソースを整合させる。 */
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

/** 現在の状態を調べ、次の処理時点または利用可能な結果を返す。 */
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

/** 入力イベントを処理し、対応するエミュレータ状態と外部出力を更新する。 */
function releaseGamepad(): void {
  gamepadController.release(emulatorReady ? emulator : undefined);
}

/** 現在の状態を外部で扱える形式へ変換して出力する。 */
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

/** 機種とROM種別からIndexedDBで衝突しない保存キーを組み立てる。 */
function romStorageKey(kind: RomTarget, suffix = "bytes", modelScope = activeModel): string {
  const scope = kind === "cgrom" ? "shared" : modelScope;
  return `rom:${kind}:${scope}:${suffix}`;
}

/** 利用者が選んだROMと表示名を次回起動用にブラウザ内へ保存する。 */
async function persistRom(kind: RomTarget, name: string, bytes: Uint8Array): Promise<void> {
  await Promise.all([
    browserStore.put(romStorageKey(kind), bytes),
    browserStore.put(romStorageKey(kind, "name"), new TextEncoder().encode(name)),
  ]);
}

/** 入力データを検証して読み込み、対応する実行状態へ反映する。 */
async function restoreRoms(): Promise<string[]> {
  const restored: string[] = [];
  // IPLはload時にresetするため、他のROMとSRAMを接続した後に最後に復元する。
  for (const kind of ["cgrom", "scsi", "ipl"] as const) {
    const bytes = await browserStore.get(romStorageKey(kind)).catch(() => undefined);
    if (!bytes) continue;
    try {
      emulator.load_rom(kind, bytes);
      const savedName = await browserStore.get(romStorageKey(kind, "name")).catch(() => undefined);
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

/** 蓄積済みの状態またはデータを取り出し、処理済みとして整理する。 */
async function clearPersistedRoms(): Promise<void> {
  const keys = [romStorageKey("cgrom"), romStorageKey("cgrom", "name")];
  for (const profile of ["x68000", "xvi", "x68030"]) {
    for (const kind of ["ipl", "scsi"] as const) {
      keys.push(romStorageKey(kind, "bytes", profile), romStorageKey(kind, "name", profile));
    }
  }
  await Promise.all(keys.map((key) => browserStore.delete(key)));
  message("保存IPL/SCSI ROMと共通CGROMをすべて消去しました（現在の実行中ROMは次の機種切替まで有効です）");
}

/** 指定値を内部状態へ反映し、依存する設定や派生値も更新する。 */
function settingsBytes(): Uint8Array {
  return new TextEncoder().encode(JSON.stringify({
    model: model.value,
    volume: $<HTMLInputElement>("volume").value,
    crt: $<HTMLInputElement>("crt").checked,
    scanline: $<HTMLInputElement>("scanline").value,
    mask: $<HTMLInputElement>("mask").value,
    curvature: $<HTMLInputElement>("curvature").value,
    displaySize: $<HTMLSelectElement>("display-size").value,
    gamepadIndex: $<HTMLSelectElement>("gamepad-index").value,
    gamepadPort: $<HTMLSelectElement>("gamepad-port").value,
    gamepadDeadzone: $<HTMLInputElement>("gamepad-deadzone").value,
    gamepadButtons: $<HTMLInputElement>("gamepad-buttons").value,
  }));
}

/** 現在の状態を外部で扱える形式へ変換して出力する。 */
function saveSettings(): Promise<void> {
  return browserStore.putSerialized("settings", settingsBytes());
}

/** 入力データを検証して読み込み、対応する実行状態へ反映する。 */
async function restoreSettings(): Promise<void> {
  const bytes = await browserStore.get("settings").catch(() => undefined);
  if (bytes) {
    try {
      const settings = JSON.parse(new TextDecoder().decode(bytes)) as Partial<Record<string, unknown>>;
      if (["x68000", "xvi", "x68030"].includes(String(settings.model))) model.value = String(settings.model);
      restoreRange("volume", settings.volume);
      if (typeof settings.crt === "boolean") $<HTMLInputElement>("crt").checked = settings.crt;
      restoreRange("scanline", settings.scanline);
      restoreRange("mask", settings.mask);
      restoreRange("curvature", settings.curvature);
      if (["native", "auto", "768x512"].includes(String(settings.displaySize))) {
        $<HTMLSelectElement>("display-size").value = String(settings.displaySize);
      }
      if (["auto", "0", "1", "2", "3"].includes(String(settings.gamepadIndex))) {
        $<HTMLSelectElement>("gamepad-index").value = String(settings.gamepadIndex);
      }
      if (["0", "1"].includes(String(settings.gamepadPort))) {
        $<HTMLSelectElement>("gamepad-port").value = String(settings.gamepadPort);
      }
      restoreRange("gamepad-deadzone", settings.gamepadDeadzone);
      if (typeof settings.gamepadButtons === "string") {
        $<HTMLInputElement>("gamepad-buttons").value = settings.gamepadButtons;
      }
    } catch (error) {
      console.warn("破損した保存設定を無視しました", error);
    }
  }
  const savedMap = await browserStore.get("keymap").catch(() => undefined);
  if (savedMap) {
    try {
      const candidate = JSON.parse(new TextDecoder().decode(savedMap)) as unknown;
      const restored = decodeKeyMap(candidate);
      keyMap = restored.keyMap;
      if (restored.migrated) await browserStore.put("keymap", encodeKeyMap(keyMap));
    } catch (error) {
      console.warn("破損したキーマップを無視しました", error);
    }
  }
  $<HTMLTextAreaElement>("keymap").value = JSON.stringify(keyMap, null, 2);
}

/** 入力データを検証して読み込み、対応する実行状態へ反映する。 */
function restoreRange(id: string, value: unknown): void {
  if (typeof value !== "string" || !Number.isFinite(Number(value))) return;
  const input = $<HTMLInputElement>(id);
  const numeric = Number(value);
  if (numeric >= Number(input.min) && numeric <= Number(input.max)) input.value = value;
}

/** ブラウザのkeydownをX68000スキャンコードへ変換して押下を通知する。 */
function keyDown(event: KeyboardEvent): void {
  if (!emulatorReady || document.activeElement !== canvas) return;
  const scancode = pressedKeys.press(event.code, keyMap);
  if (scancode === undefined) return;
  event.preventDefault();
  // 実機キーボードのtypematic相当としてブラウザのrepeat makeも配送する。
  emulator.set_key(scancode, true);
}

/** ブラウザのkeyupをX68000スキャンコードへ変換して解放を通知する。 */
function keyUp(event: KeyboardEvent): void {
  const released = pressedKeys.release(event.code);
  if (released === undefined) return;
  event.preventDefault();
  if (emulatorReady && released.sendBreak) emulator.set_key(released.scancode, false);
}

/** 入力イベントを処理し、対応するエミュレータ状態と外部出力を更新する。 */
function releaseAllKeys(): void {
  const scancodes = pressedKeys.drain();
  if (emulatorReady) for (const scancode of scancodes) emulator.set_key(scancode, false);
}

/** 入力イベントを処理し、対応するエミュレータ状態と外部出力を更新する。 */
function releaseTransientInputs(): void {
  releaseAllKeys();
  if (emulatorReady) {
    for (const button of pressedMouseButtons) emulator.set_mouse_button(button, false);
  }
  pressedMouseButtons.clear();
  releaseGamepad();
}

/** 関連コンポーネントを接続し、イベントやデータが伝達されるよう設定する。 */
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
    if (document.visibilityState === "hidden") releaseTransientInputs();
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
  /** 指定値を内部状態へ反映し、依存する設定や派生値も更新する。 */
  const updateGamepadSettings = () => {
    releaseGamepad();
    void saveSettings().catch(console.warn);
  };
  for (const select of [gamepadIndexSelect, gamepadPortSelect]) {
    select.onchange = updateGamepadSettings;
  }
  for (const input of [gamepadDeadzoneInput, gamepadButtonsInput]) {
    input.oninput = () => {
      releaseGamepad();
      void saveSettings().catch(console.warn);
    };
  }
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
  /** UIで選択中の保存状態スロット番号を返す。 */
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

/** 現在の状態や結果を利用者向けの診断情報として提示する。 */
function showError(error: unknown): void {
  console.error(error);
  message(String(error), true);
}

/** ブラウザの描画時刻に合わせてエミュレーション・映像・音声・入力を更新する。 */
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
  if (audioEnabled && audioNode) {
    const samples = emulator.drain_audio();
    if (samples.length) audioNode.port.postMessage(samples, [samples.buffer]);
  }
  if (midiOutput) {
    const midi = emulator.drain_midi();
    if (midi.length) {
      for (const messageBytes of midiParser.push(midi)) {
        try {
          midiOutput.send(messageBytes);
        } catch (error) {
          // デバイス切断や権限変更でもエミュレーション自体は継続する。
          console.warn("MIDI output failed", error);
        }
      }
    }
  }
  uiFrames += 1;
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
  requestAnimationFrame(animate);
}

void main().catch(showError);
