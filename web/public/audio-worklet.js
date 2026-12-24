// 固定サイズ・ゼロアロケーションのステレオPCMリングバッファ。
// Dynamic Rate Control (DRC) + 32サンプルのデクリック・クロスフェードにより、
// ブラウザのRAFジッタやクロック差による「プツプツ音」と遅延蓄積を同時に防ぐ。
const INPUT_SAMPLE_RATE = 48_000;
const RING_FRAMES = 16_384;
const RING_MASK = RING_FRAMES - 1;
const PREBUFFER_FRAMES = 1_920; // 約 40ms @ 48kHz（RAFジッタ2フレーム分を吸収）
const TARGET_FRAMES = 2_400; // 約 50ms @ 48kHz（低遅延かつ音切れしない定常目標長）
const MAX_QUEUED_FRAMES = 5_760; // 約 120ms @ 48kHz（復帰時の上限）
const MAX_DRC_SKEW = 0.012; // 最大 ±1.2% の滑らかな動的レート補正
const CROSSFADE_SAMPLES = 32; // 不連続回避用のデクリック長（約 0.67ms）

class X68kAudioProcessor extends AudioWorkletProcessor {
  /** PCMリングバッファとDRC・デクリック状態を初期化する。 */
  constructor() {
    super();
    this.left = new Float32Array(RING_FRAMES);
    this.right = new Float32Array(RING_FRAMES);
    this.readIndex = 0;
    this.readFrac = 0;
    this.writeIndex = 0;
    this.queuedFrames = 0;
    this.playing = false;
    this.smoothedFill = TARGET_FRAMES;
    this.lastLeft = 0;
    this.lastRight = 0;
    this.underrunActive = false;
    this.fadeRemaining = 0;
    this.fadeFromLeft = 0;
    this.fadeFromRight = 0;
    this.baseRatio = INPUT_SAMPLE_RATE / (typeof sampleRate === "number" && sampleRate > 0 ? sampleRate : INPUT_SAMPLE_RATE);

    // メインスレッドから届いたPCMまたはリセット要求を音声スレッドのリングバッファへ反映する。
    this.port.onmessage = (event) => {
      const data = event.data;
      if (data && data.type === "reset") {
        this.resetQueue();
        return;
      }
      if (!(data instanceof Float32Array) || data.length < 2) return;
      const incomingFrames = data.length >> 1;

      // 1チャンクがリング容量を超える極端な場合は末尾だけを取り込む。
      let srcStart = 0;
      let framesToWrite = incomingFrames;
      if (framesToWrite > RING_FRAMES - 1) {
        srcStart = (framesToWrite - (RING_FRAMES - 1)) << 1;
        framesToWrite = RING_FRAMES - 1;
      }

      // 空き容量が不足する場合は古い未再生フレームを先に捨てる。
      const overflowRing = this.queuedFrames + framesToWrite - (RING_FRAMES - 1);
      if (overflowRing > 0) {
        this.armCrossfade();
        this.readIndex = (this.readIndex + overflowRing) & RING_MASK;
        this.readFrac = 0;
        this.queuedFrames -= overflowRing;
      }

      let write = this.writeIndex;
      for (let i = 0, src = srcStart; i < framesToWrite; i += 1, src += 2) {
        this.left[write] = data[src];
        this.right[write] = data[src + 1];
        write = (write + 1) & RING_MASK;
      }
      this.writeIndex = write;
      this.queuedFrames += framesToWrite;

      // タブ復帰やGC停止後に古い音が溜まった場合は、クロスフェード付きで目標遅延へ戻す。
      if (this.queuedFrames > MAX_QUEUED_FRAMES) {
        this.armCrossfade();
        const drop = this.queuedFrames - TARGET_FRAMES;
        this.readIndex = (this.readIndex + drop) & RING_MASK;
        this.readFrac = 0;
        this.queuedFrames -= drop;
        this.smoothedFill = this.queuedFrames;
      }
    };
  }

  /** 読み出し位置の不連続点にデクリック用クロスフェードを設定する。 */
  armCrossfade() {
    this.fadeFromLeft = this.lastLeft;
    this.fadeFromRight = this.lastRight;
    this.fadeRemaining = CROSSFADE_SAMPLES;
  }

  /** 未再生PCMを破棄し、再バッファ開始前の無音状態へ戻す。 */
  resetQueue() {
    this.readIndex = 0;
    this.readFrac = 0;
    this.writeIndex = 0;
    this.queuedFrames = 0;
    this.playing = false;
    this.smoothedFill = TARGET_FRAMES;
    this.lastLeft = 0;
    this.lastRight = 0;
    this.underrunActive = false;
    this.fadeRemaining = 0;
    this.fadeFromLeft = 0;
    this.fadeFromRight = 0;
  }

  /** AudioWorkletの出力周期ごとにDRC付き線形補間＋デクリックで滑らかにPCMを出力する。 */
  process(_inputs, outputs) {
    const output = outputs[0];
    if (!output || output.length < 2) return true;
    const outLeft = output[0];
    const outRight = output[1];
    const frames = outLeft.length;

    if (!this.playing) {
      if (this.queuedFrames < PREBUFFER_FRAMES) {
        outLeft.fill(0);
        outRight.fill(0);
        return true;
      }
      this.playing = true;
      this.smoothedFill = this.queuedFrames;
      this.underrunActive = false;
      this.armCrossfade();
    }

    // 緩やかな指数移動平均でジッタを平滑化し、目標遅延へ向かって音程揺れなく追従する。
    this.smoothedFill += (this.queuedFrames - this.smoothedFill) * 0.02;
    const error = Math.max(-1, Math.min(1, (this.smoothedFill - TARGET_FRAMES) / TARGET_FRAMES));
    const step = this.baseRatio * (1 + error * MAX_DRC_SKEW);

    let readIndex = this.readIndex;
    let readFrac = this.readFrac;
    let queued = this.queuedFrames;
    let lastL = this.lastLeft;
    let lastR = this.lastRight;
    let underrun = this.underrunActive;
    let fadeRemaining = this.fadeRemaining;
    let fadeFromL = this.fadeFromLeft;
    let fadeFromR = this.fadeFromRight;

    for (let i = 0; i < frames; i += 1) {
      if (queued <= 1) {
        // 一時的なアンダーラン時は直前サンプルを滑らかに減衰し、復帰時にクロスフェードする。
        underrun = true;
        readFrac = 0;
        lastL *= 0.96;
        lastR *= 0.96;
        outLeft[i] = lastL;
        outRight[i] = lastR;
        continue;
      }
      if (underrun) {
        underrun = false;
        fadeFromL = lastL;
        fadeFromR = lastR;
        fadeRemaining = CROSSFADE_SAMPLES;
      }
      const nextIndex = (readIndex + 1) & RING_MASK;
      const frac = readFrac;
      let l = this.left[readIndex] + (this.left[nextIndex] - this.left[readIndex]) * frac;
      let r = this.right[readIndex] + (this.right[nextIndex] - this.right[readIndex]) * frac;
      if (fadeRemaining > 0) {
        const blend = (CROSSFADE_SAMPLES - fadeRemaining + 1) / CROSSFADE_SAMPLES;
        l = fadeFromL + (l - fadeFromL) * blend;
        r = fadeFromR + (r - fadeFromR) * blend;
        fadeRemaining -= 1;
      }
      outLeft[i] = l;
      outRight[i] = r;
      lastL = l;
      lastR = r;

      readFrac += step;
      const advance = readFrac | 0;
      if (advance > 0) {
        const consume = advance < queued ? advance : queued - 1;
        readIndex = (readIndex + consume) & RING_MASK;
        queued -= consume;
        readFrac -= advance;
      }
    }

    this.readIndex = readIndex;
    this.readFrac = readFrac;
    this.queuedFrames = queued;
    this.lastLeft = lastL;
    this.lastRight = lastR;
    this.underrunActive = underrun;
    this.fadeRemaining = fadeRemaining;
    this.fadeFromLeft = fadeFromL;
    this.fadeFromRight = fadeFromR;
    return true;
  }
}

registerProcessor("x68k-audio", X68kAudioProcessor);
