// 固定サイズ・ゼロアロケーションのステレオPCMリングバッファ。
// 16,384フレーム（約341ms @ 48kHz）を事前確保し、音声スレッド上のGC停止を防ぐ。
const RING_FRAMES = 16_384;
const RING_MASK = RING_FRAMES - 1;
const MAX_QUEUED_FRAMES = 9_600;
const PREBUFFER_FRAMES = 2_400;

class X68kAudioProcessor extends AudioWorkletProcessor {
  /** PCMリングバッファを初期化し、MessagePortから届くステレオブロックの受信処理を登録する。 */
  constructor() {
    super();
    this.left = new Float32Array(RING_FRAMES);
    this.right = new Float32Array(RING_FRAMES);
    this.readIndex = 0;
    this.writeIndex = 0;
    this.queuedFrames = 0;
    this.playing = false;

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
      if (framesToWrite > RING_FRAMES) {
        srcStart = (framesToWrite - RING_FRAMES) << 1;
        framesToWrite = RING_FRAMES;
      }

      // 空き容量が不足する場合は古い未再生フレームを先に捨てる。
      const overflowRing = this.queuedFrames + framesToWrite - RING_FRAMES;
      if (overflowRing > 0) {
        this.readIndex = (this.readIndex + overflowRing) & RING_MASK;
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

      // AudioContext停止中に古い音が無制限に溜まった場合は、200ms以内へ
      // 追い付かせる。通常再生中はproducer/consumerとも48kHzなので通らない。
      if (this.queuedFrames > MAX_QUEUED_FRAMES) {
        const drop = this.queuedFrames - MAX_QUEUED_FRAMES;
        this.readIndex = (this.readIndex + drop) & RING_MASK;
        this.queuedFrames -= drop;
      }
    };
  }

  /** 未再生PCMを破棄し、再バッファ開始前の無音状態へ戻す。 */
  resetQueue() {
    this.readIndex = 0;
    this.writeIndex = 0;
    this.queuedFrames = 0;
    this.playing = false;
  }

  /** AudioWorkletの出力周期ごとにPCMを左右チャンネルへ供給する。 */
  process(_inputs, outputs) {
    const output = outputs[0];
    if (!output || output.length < 2) return true;
    const outLeft = output[0];
    const outRight = output[1];
    const frames = outLeft.length;

    // 3 emulation frames（約50ms）を先に確保し、RAFやGCの短い揺れを
    // AudioWorkletの128-frame周期へ露出させない。
    if (!this.playing) {
      if (this.queuedFrames < PREBUFFER_FRAMES) {
        outLeft.fill(0);
        outRight.fill(0);
        return true;
      }
      this.playing = true;
    }

    const available = this.queuedFrames < frames ? this.queuedFrames : frames;
    let read = this.readIndex;
    for (let i = 0; i < available; i += 1) {
      outLeft[i] = this.left[read];
      outRight[i] = this.right[read];
      read = (read + 1) & RING_MASK;
    }
    this.readIndex = read;
    this.queuedFrames -= available;

    if (available < frames) {
      outLeft.fill(0, available);
      outRight.fill(0, available);
      this.playing = false;
    }
    return true;
  }
}

registerProcessor("x68k-audio", X68kAudioProcessor);
