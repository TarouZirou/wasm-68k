/** Neptune-X (Ethernet) および RS-232C 仮想モデム向けの WebSocket インターネットブリッジ。 */

export interface EthernetBridgeSink {
  drain_ethernet_tx(): Uint8Array[];
  push_ethernet_rx(frame: Uint8Array): boolean;
}

export interface ModemBridgeSink {
  set_modem_carrier(connected: boolean): void;
  drain_serial_tx(): Uint8Array;
  push_serial_rx(bytes: Uint8Array): void;
  drain_modem_events(): string[];
}

/** WebSocketバイナリフレーム経由でNeptune-XのL2 Ethernetフレームを中継する。 */
export class NeptuneBridge {
  private socket: WebSocket | undefined;
  private statusText = "未接続";
  private readonly onStatus: (text: string) => void;

  constructor(onStatus: (text: string) => void) {
    this.onStatus = onStatus;
  }

  get connected(): boolean {
    return this.socket?.readyState === WebSocket.OPEN;
  }

  get active(): boolean {
    return this.socket !== undefined;
  }

  get status(): string {
    return this.statusText;
  }

  /** 指定された `ws://` / `wss://` リレーURLへ接続する。 */
  connect(url: string, getSink: () => EthernetBridgeSink | undefined): void {
    this.disconnect();
    const trimmed = url.trim();
    if (!/^wss?:\/\//i.test(trimmed)) {
      this.setStatus("ws:// または wss:// URLを指定してください");
      return;
    }
    this.setStatus("接続中…");
    const ws = new WebSocket(trimmed);
    ws.binaryType = "arraybuffer";
    this.socket = ws;

    ws.onopen = () => {
      if (this.socket !== ws) return;
      this.setStatus("接続済み");
    };
    ws.onmessage = (event) => {
      if (this.socket !== ws) return;
      const sink = getSink();
      if (!sink) return;
      if (event.data instanceof ArrayBuffer) {
        sink.push_ethernet_rx(new Uint8Array(event.data));
      } else if (event.data instanceof Blob) {
        void event.data.arrayBuffer().then((buf) => {
          if (this.socket === ws) getSink()?.push_ethernet_rx(new Uint8Array(buf));
        });
      }
    };
    ws.onerror = () => {
      if (this.socket !== ws) return;
      this.setStatus("接続エラー");
    };
    ws.onclose = () => {
      if (this.socket !== ws) return;
      this.socket = undefined;
      this.setStatus("未接続");
    };
  }

  /** WebSocket接続を閉じる。 */
  disconnect(): void {
    const ws = this.socket;
    this.socket = undefined;
    if (ws) {
      ws.onopen = null;
      ws.onmessage = null;
      ws.onerror = null;
      ws.onclose = null;
      if (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING) {
        ws.close();
      }
    }
    this.setStatus("未接続");
  }

  /** コアから送信されたEthernetフレームをWebSocketへ送り出す。 */
  pump(sink: EthernetBridgeSink): void {
    const frames = sink.drain_ethernet_tx();
    if (!frames.length || !this.socket || this.socket.readyState !== WebSocket.OPEN) return;
    for (const frame of frames) {
      this.socket.send(frame);
    }
  }

  private setStatus(text: string): void {
    this.statusText = text;
    this.onStatus(text);
  }
}

/** RS-232C仮想モデムの `ATDT` / `ATH` イベントとシリアルストリームをWebSocketへ橋渡しする。 */
export class ModemBridge {
  private socket: WebSocket | undefined;
  private statusText = "待機中";
  private readonly onStatus: (text: string) => void;
  private readonly getGatewayUrl: () => string;

  constructor(onStatus: (text: string) => void, getGatewayUrl: () => string) {
    this.onStatus = onStatus;
    this.getGatewayUrl = getGatewayUrl;
  }

  /** 1フレームごとにモデムイベントとTXシリアルデータを処理する。 */
  pump(sink: ModemBridgeSink): void {
    for (const event of sink.drain_modem_events()) {
      if (event === "hangup") {
        this.closeSocket();
        this.setStatus("切断済み");
      } else if (event.startsWith("dial:")) {
        this.dial(event.slice(5), sink);
      }
    }
    const tx = sink.drain_serial_tx();
    if (tx.length && this.socket && this.socket.readyState === WebSocket.OPEN) {
      this.socket.send(tx);
    }
  }

  /** 接続中のソケットを破棄する。 */
  disconnect(): void {
    this.closeSocket();
    this.setStatus("待機中");
  }

  private dial(target: string, sink: ModemBridgeSink): void {
    this.closeSocket();
    const url = this.resolveDialUrl(target);
    if (!url) {
      this.setStatus(`接続先未設定: ${target}`);
      sink.set_modem_carrier(false);
      return;
    }
    this.setStatus(`ダイヤル中: ${target}`);
    const ws = new WebSocket(url);
    ws.binaryType = "arraybuffer";
    this.socket = ws;

    ws.onopen = () => {
      if (this.socket !== ws) return;
      this.setStatus(`接続中: ${target}`);
      sink.set_modem_carrier(true);
    };
    ws.onmessage = (event) => {
      if (this.socket !== ws) return;
      if (event.data instanceof ArrayBuffer) {
        sink.push_serial_rx(new Uint8Array(event.data));
      } else if (typeof event.data === "string") {
        sink.push_serial_rx(new TextEncoder().encode(event.data));
      }
    };
    ws.onerror = () => {
      if (this.socket !== ws) return;
      this.setStatus("接続エラー");
    };
    ws.onclose = () => {
      if (this.socket !== ws) return;
      this.socket = undefined;
      this.setStatus("切断済み");
      sink.set_modem_carrier(false);
    };
  }

  private resolveDialUrl(target: string): string | undefined {
    const trimmed = target.trim();
    if (/^wss?:\/\//i.test(trimmed)) return trimmed;
    const base = this.getGatewayUrl().trim();
    if (!/^wss?:\/\//i.test(base)) return undefined;
    const separator = base.includes("?") ? "&" : "?";
    return `${base}${separator}target=${encodeURIComponent(trimmed)}`;
  }

  private closeSocket(): void {
    const ws = this.socket;
    this.socket = undefined;
    if (ws) {
      ws.onopen = null;
      ws.onmessage = null;
      ws.onerror = null;
      ws.onclose = null;
      if (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING) {
        ws.close();
      }
    }
  }

  private setStatus(text: string): void {
    this.statusText = text;
    this.onStatus(text);
  }
}
