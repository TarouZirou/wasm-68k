/** X68000 CZ-6BM1から出力される生MIDIバイト列をWeb MIDIメッセージ単位へ組み立てる。 */
export class MidiParser {
  private runningStatus: number | undefined;
  private message: number[] = [];
  private expected = 0;
  private sysex = false;

  /** 入力バイト列を解析し、完成したMIDIメッセージ配列を返す。 */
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
