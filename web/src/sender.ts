// Node runs this file directly for the tests, which needs the extension.
import { type CastStats, Meter } from "./stats.ts";

declare const __APP_VERSION__: string;
type Resolution = { width: number; height: number };
type Capabilities = {
  display_resolution?: Resolution;
  media: { version: number; receive_codecs: { video: string[]; audio: string[] }; max_resolution?: Resolution }[];
};
type Configuration = Resolution & { version: number };
type Ice = { type: "ice"; mline: number; candidate: string };
type ClientMessage = Ice | { type: "hello"; app_version: string } | { type: "stop" } | { type: "request"; media_version: number; sdp: string }
  | { type: "offer"; media_version: number; sdp: string; proof?: string }
  | { type: "pair"; pin?: string } | { type: "resume"; proof: string };
type ServerMessage = Ice | { type: "stopped" | "wrong_pin" | "pin_required" | "access_changed" }
  | { type: "busy"; reason: string }
  | ({ type: "policy"; app_version: string; version: number; require_pin: boolean; challenge: string } & Capabilities)
  | ({ type: "capabilities" } & Capabilities) | { type: "rejected" }
  | { type: "paired"; require_pin: boolean }
  | { type: "granted"; resume_key: string } | { type: "resumed"; proof: string }
  | { type: "answer"; media_version: number; sdp: string; proof?: string } | { type: "error"; code: string; message: string };

export type SenderPhase = "idle" | "connecting" | "pin" | "pairing" | "ready" | "picking"
  | "negotiating" | "sharing" | "reconnecting" | "pair-again";
export type SenderState = {
  active: boolean;
  hasCapture: boolean;
  phase: SenderPhase;
  message: string;
  pairing?: "pin" | "open";
  error?: "wrong-pin" | "picker-canceled" | "version-mismatch";
  stats?: CastStats;
};

const recoveryTimeout = 30_000;
const statsInterval = 1_000;
const recoveryTimeoutMessage = "Lost the connection to the sender.";
const signalingVersions = [1];
const mediaVersions = [1];
const protocol = (version: number) => "softscreen.v" + version;
const messageLimit = 128 * 1024;
const iceQueueLimit = 256;
const candidateLimit = 8192;
// Browsers reject larger constraints, and Chromium keeps the previous limit when given none.
const unlimitedSide = 0x7fff_ffff;
const hex64 = /^[0-9a-f]{64}$/;
const codecId = /^[a-z0-9][a-z0-9._-]*$/;
const reloadHint = "This page is incompatible with the receiver. Reload the page.";
const connectHint = "Could not connect to the receiver. Try reloading the page.";
const invalidMessage = "The receiver sent an invalid message.";
const loneSurrogate = /[\uD800-\uDFFF]/u;
// Thrown when the receiver speaks another protocol version.
const incompatible = new Error(reloadHint);
const errorCopy = new Map([
  ["incompatible_format", "Incompatible cast. The receiver does not support the video or audio format."],
  ["unsupported_version", reloadHint],
]);

const utf8Length = (text: string) => new TextEncoder().encode(text).length;
const isObject = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);
const only = (value: object, ...keys: string[]) => Object.keys(value).every(key => keys.includes(key));
const isHex = (value: unknown) => typeof value === "string" && hex64.test(value);
const isCodecs = (value: unknown) => isObject(value) && only(value, "video", "audio") &&
  [value.video, value.audio].every(ids => Array.isArray(ids) && new Set(ids).size === ids.length &&
    ids.every(id => typeof id === "string" && codecId.test(id)));

const versionNumber = (value: unknown) =>
  typeof value === "number" && Number.isInteger(value) && value > 0 && value <= 65535;
const resolution = (value: unknown) => value === undefined ||
  (isObject(value) && only(value, "width", "height") && [value.width, value.height].every(
    n => typeof n === "number" && Number.isInteger(n) && n > 0 && n <= 0xffff_ffff,
  ));

function capabilities(message: Record<string, unknown>) {
  const media = message.media;
  return resolution(message.display_resolution) && Array.isArray(media) &&
    media.every(m => isObject(m) && only(m, "version", "receive_codecs", "max_resolution") &&
      versionNumber(m.version) && isCodecs(m.receive_codecs) && resolution(m.max_resolution)) &&
    new Set(media.map(m => m.version)).size === media.length;
}

function selectMedia(policy: Capabilities, audio: boolean): Configuration {
  const selected = policy.media.filter(m => mediaVersions.includes(m.version) && m.receive_codecs.video.includes("vp8") &&
    (!audio || m.receive_codecs.audio.includes("opus"))).sort((a, b) => b.version - a.version)[0];
  if (!selected) throw new Error(errorCopy.get("incompatible_format"));
  const limit = (axis: keyof Resolution) => Math.min(unlimitedSide,
    policy.display_resolution?.[axis] ?? unlimitedSide, selected.max_resolution?.[axis] ?? unlimitedSide);
  const width = limit("width");
  const height = limit("height");
  if (width === 1 || height === 1) throw new Error("The receiver's video limit is too small for browser casting.");
  return { version: selected.version, width, height };
}

function scale(stream: MediaStream, { width, height }: Resolution) {
  return stream.getVideoTracks()[0].applyConstraints({ width: { max: width }, height: { max: height } });
}

// JSON.parse discards duplicate keys and the original spelling of numbers.
function topLevelFields(text: string) {
  const fields = new Map<string, { count: number; afterKey: number }>();
  let depth = 0;
  let key = false;
  for (let index = 0; index < text.length; index++) {
    const char = text[index];
    if (char === '"') {
      const start = index;
      while (text[++index] !== '"') if (text[index] === "\\") index++;
      if (key) {
        const name: string = JSON.parse(text.slice(start, index + 1));
        fields.set(name, { count: (fields.get(name)?.count ?? 0) + 1, afterKey: index + 1 });
      }
      key = false;
    } else if (char === "{" || char === "[") key = ++depth === 1;
    else if (char === "}" || char === "]") depth--;
    else if (char === ",") key = depth === 1;
  }
  return fields;
}

function valid(message: Record<string, unknown>) {
  switch (message.type) {
    case "stopped":
    case "wrong_pin":
    case "pin_required":
    case "access_changed":
      return only(message, "type");
    case "busy":
      return only(message, "type", "reason") && typeof message.reason === "string";
    case "error":
      return only(message, "type", "code", "message") &&
        typeof message.code === "string" && typeof message.message === "string" &&
        /[^\p{White_Space}\uFEFF]/u.test(message.message);
    case "policy":
      return only(message, "type", "version", "app_version", "require_pin", "media", "display_resolution", "challenge") &&
        typeof message.require_pin === "boolean" && isHex(message.challenge) && capabilities(message) &&
        typeof message.app_version === "string" && message.app_version.trim().length > 0;
    case "capabilities":
      return only(message, "type", "media", "display_resolution") && capabilities(message);
    case "rejected":
      return only(message, "type");
    case "paired":
      return only(message, "type", "require_pin") && typeof message.require_pin === "boolean";
    case "granted":
      return only(message, "type", "resume_key") && isHex(message.resume_key);
    case "resumed":
      return only(message, "type", "proof") && isHex(message.proof);
    case "answer":
      return only(message, "type", "media_version", "sdp", "proof") && versionNumber(message.media_version) && typeof message.sdp === "string" &&
        (message.proof === undefined || isHex(message.proof));
    case "ice":
      return only(message, "type", "mline", "candidate") && typeof message.mline === "number" && Number.isInteger(message.mline) &&
        message.mline >= 0 && message.mline <= 0xffff_ffff && typeof message.candidate === "string";
  }
  return false;
}

// `bootstrap` is the selected WebSocket subprotocol version when `data` is the socket's first frame.
function parseMessage(data: unknown, bootstrap?: number): ServerMessage {
  if (typeof data !== "string" || utf8Length(data) > messageLimit) throw new Error();
  const message = JSON.parse(data, (key, value, context?: { source?: string }) => {
    if (typeof value === "number" && context?.source && !/^[0-9]+$/.test(context.source)) throw new Error();
    if (loneSurrogate.test(key) || (typeof value === "string" && loneSurrogate.test(value))) throw new Error();
    return value;
  });
  if (!isObject(message)) throw new Error();
  const fields = topLevelFields(data);
  const integerValue = /[ \t\r\n]*:[ \t\r\n]*(?:0|[1-9][0-9]*)[ \t\r\n]*(?=[,}])/y;
  const wireInteger = (key: string) => {
    const field = fields.get(key);
    if (!field) return false;
    integerValue.lastIndex = field.afterKey;
    return integerValue.test(data);
  };
  if (fields.get("type")?.count !== 1) throw new Error();
  if (bootstrap === undefined) {
    if (message.type === "policy") throw new Error();
  } else if (message.type === "policy") {
    // The selected version is checked before the rest of the policy.
    const selected = message.version;
    if (fields.get("version")?.count !== 1 || !wireInteger("version") ||
        typeof selected !== "number" || selected < 1 || selected > 65535) throw new Error();
    if (selected !== bootstrap) throw incompatible;
  } else if (message.type !== "error" || message.code !== "unsupported_version") throw new Error();
  if (!valid(message)) throw new Error();
  if (message.type === "ice" && !wireInteger("mline")) throw new Error();
  if (message.type === "answer" && !wireInteger("media_version")) throw new Error();
  if (bootstrap !== undefined && message.code === "unsupported_version") throw incompatible;
  return message as ServerMessage;
}

// Only generic errors show the receiver's text. Unknown codes are generic failures with local copy.
function errorText({ code, message }: { code: string; message: string }) {
  if (code === "generic") return message;
  return errorCopy.get(code) ?? "The receiver could not complete the cast.";
}

function decodeHex(hex: string) {
  const bytes = new Uint8Array(32);
  for (let index = 0; index < bytes.length; index++) {
    bytes[index] = Number.parseInt(hex.slice(index * 2, index * 2 + 2), 16);
  }
  return bytes;
}

function resumePayload(version: number, challenge: Uint8Array, direction: number, mediaVersion?: number, sdp = "") {
  // Each proof covers the selected version, this redial's challenge, and its direction.
  // SDP proofs also bind the DTLS fingerprints to this redial.
  const description = new TextEncoder().encode(sdp);
  const offset = mediaVersion === undefined ? 35 : 37;
  const payload = new Uint8Array(offset + description.length);
  payload.set([version >> 8, version & 0xff, ...challenge, direction]);
  if (mediaVersion !== undefined) new DataView(payload.buffer).setUint16(35, mediaVersion);
  payload.set(description, offset);
  return payload;
}

function addTrack(peer: RTCPeerConnection, track: MediaStreamTrack, stream: MediaStream) {
  const mime = track.kind === "video" ? "video/VP8" : "audio/opus";
  const codecs = RTCRtpSender.getCapabilities(track.kind)?.codecs
    .filter(codec => codec.mimeType.toLowerCase() === mime.toLowerCase());
  if (!codecs?.length) throw new Error(`This browser cannot send ${mime}.`);
  const transceiver = peer.addTransceiver(track, { direction: "sendonly", streams: [stream] });
  transceiver.setCodecPreferences(codecs);
}

async function addIce(peer: RTCPeerConnection, { mline, candidate }: Ice) {
  try {
    await peer.addIceCandidate({ sdpMLineIndex: mline, candidate });
  } catch {
    throw new Error(invalidMessage);
  }
}

export class Sender {
  private readonly update: (state: SenderState) => void;
  private state: SenderState = { active: false, hasCapture: false, phase: "idle", message: "" };
  private closed = false;
  private picking = false;
  private pairing?: SenderState["pairing"];
  private stream?: MediaStream;
  private socket?: WebSocket;
  private requestSocket?: WebSocket;
  private peer?: RTCPeerConnection;
  private disconnectTimer?: ReturnType<typeof setTimeout>;
  private retryTimer?: ReturnType<typeof setTimeout>;
  // Runs while the peer is connected.
  private statsTimer?: ReturnType<typeof setInterval>;
  // Pairing again starts a new total. Resuming keeps the same meter.
  private meter = new Meter();
  // Each queue belongs to the current peer and is undefined once its candidates flow directly.
  // Local candidates wait for the grant or the signed reattach offer. Remote ones wait for the answer.
  private localIce?: Ice[];
  private remoteIce?: Ice[];
  private mediaLines = 0;
  private answered = false;
  private resumeSecret?: Uint8Array<ArrayBuffer>;
  private resumeChallenge?: Uint8Array<ArrayBuffer>;
  // The version the receiver selected for the paired session, offered again on every redial.
  private version = signalingVersions[0];
  // From the newest policy, for the next offer.
  private capabilities!: Capabilities;
  private configuration?: Configuration;
  private proposal?: { configuration: Configuration; offer?: RTCSessionDescriptionInit };
  private nextUpdate?: Capabilities;
  private resumeSent = false;
  private resumeVerification?: Promise<boolean>;

  constructor(update: (state: SenderState) => void) {
    this.update = update;
  }

  private get phase() {
    return this.state.phase;
  }

  start() {
    if (this.closed || this.phase !== "idle") return;
    this.connect();
  }

  submitPin(pin: string) {
    if (this.phase !== "pin") return;
    if (!/^[0-9]{6}$/.test(pin)) {
      this.setPhase("pin", "Enter the six-digit PIN from the receiver.");
      return;
    }
    this.pair(pin);
  }

  pairAgain() {
    if (this.phase !== "pair-again") return;
    if (this.requestSocket) this.send({ type: "stop" }, this.requestSocket);
    this.closePreviousRequestSocket();
    this.meter = new Meter();
    this.connect();
  }

  private connect() {
    this.setPhase("connecting", "Connecting to the receiver.");
    this.dial();
  }

  async share() {
    if (this.phase !== "ready" || this.socket?.readyState !== WebSocket.OPEN) return;
    this.picking = true;
    this.setPhase("picking", "Choose what to share.");
    try {
      if (!navigator.mediaDevices?.getDisplayMedia) {
        throw new Error("Screen sharing requires a browser with screen capture and a trusted HTTPS connection.");
      }
      const stream = await navigator.mediaDevices.getDisplayMedia({ video: true, audio: true });
      this.picking = false;
      // The browser picker can return tracks after Stop or after the page closes.
      if (this.closed) {
        stream.getTracks().forEach(track => track.stop());
        return;
      }
      this.stream = stream;
      const video = stream.getVideoTracks()[0];
      if (!video || video.readyState === "ended") throw new Error("No screen is available to share.");
      video.onended = () => this.stop();
      const audio = stream.getAudioTracks()[0];
      if (audio) audio.onended = () => this.showSharingStatus();
    } catch (error) {
      this.picking = false;
      if (error instanceof DOMException && error.name === "NotAllowedError") {
        if (!this.closed && this.pairing) {
          this.setPhase("ready", "Screen sharing was canceled or permission was denied.", "picker-canceled");
        }
      } else {
        this.fail(error);
      }
      return;
    }
    if (this.pairing) await this.negotiate();
    else this.setPhase(this.phase, this.state.message, this.state.error);
  }

  private dial(resuming = false) {
    try {
      const versions = resuming ? [this.version] : signalingVersions;
      const url = new URL("/session", location.origin);
      if (url.protocol !== "https:") throw new Error("Open the receiver's HTTPS page to share your screen.");
      url.protocol = "wss:";
      const socket = new WebSocket(url, versions.map(protocol));
      this.socket = socket;
      const lost = () => {
        if (this.requestSocket === socket) {
          this.requestSocket = undefined;
          if (this.socket !== socket) socket.close();
        }
        if (this.socket !== socket) return;
        if (this.resumeSecret) return this.reconnect(resuming);
        const message = this.phase === "connecting" ? connectHint
          : "Lost the connection to the receiver.";
        if (this.stream || this.picking) this.requirePairAgain(message);
        else this.finish(message);
      };
      socket.onerror = socket.onclose = () => {
        // A final reply can arrive before close while the resume proof is being verified.
        if (this.socket === socket && this.resumeVerification) void this.resumeVerification.then(lost);
        else lost();
      };
      let bootstrap = true;
      socket.onmessage = event => {
        const first = bootstrap ? versions.find(v => protocol(v) === socket.protocol) ?? 0 : undefined;
        bootstrap = false;
        if (this.socket !== socket && this.requestSocket !== socket) return;
        void this.receive(socket, event.data, resuming, first).catch(error => {
          if (this.socket !== socket) return;
          if (error === incompatible) {
            if (resuming) this.requirePairAgain(reloadHint);
            else this.finish(reloadHint, "version-mismatch");
          } else if (resuming && this.requestSocket !== socket) {
            if (first !== undefined) this.requirePairAgain(connectHint);
            else this.resumeRejected();
          } else this.fail(error);
        });
      };
    } catch (error) {
      if (this.stream || this.picking) this.requirePairAgain(connectHint);
      else this.fail(error);
    }
  }

  stop() {
    this.abort("");
  }

  private abort(message: string) {
    if (this.requestSocket) this.send({ type: "stop" }, this.requestSocket);
    // The receiver only attaches this socket if it authenticates the preceding Resume.
    if (this.resumeSent && this.socket !== this.requestSocket) this.send({ type: "stop" });
    this.finish(message);
  }

  private setPhase(phase: SenderPhase, message: string, error?: SenderState["error"]) {
    this.state = {
      active: phase !== "idle",
      hasCapture: this.stream !== undefined,
      phase,
      message,
      pairing: phase === "ready" ? this.pairing : undefined,
      error,
      stats: this.closed ? undefined : this.meter.stats,
    };
    this.update(this.state);
  }

  private startStats(peer: RTCPeerConnection) {
    let pending = false;
    this.statsTimer = setInterval(async () => {
      if (pending) return;
      pending = true;
      await this.readStats(peer);
      pending = false;
    }, statsInterval);
  }

  private async readStats(peer: RTCPeerConnection) {
    const { meter, statsTimer } = this;
    // After a failure, the next report covers the missed interval.
    const report = await peer.getStats().catch(() => undefined);
    if (!report || this.closed || this.meter !== meter) return;
    // The connection can end or come back while the browser collects the report.
    const live = statsTimer !== undefined && this.statsTimer === statsTimer;
    const audio = this.stream?.getAudioTracks().some(track => track.readyState === "live") ?? false;
    meter.record(peer, report, live, audio);
    this.setPhase(this.phase, this.state.message, this.state.error);
  }

  private pauseStats() {
    clearInterval(this.statsTimer);
    this.statsTimer = undefined;
    this.meter.pause();
  }

  private pair(pin?: string) {
    this.setPhase("pairing", "Pairing with the receiver.");
    this.send({ type: "pair", pin });
  }

  private async negotiate() {
    const socket = this.socket;
    this.setPhase("negotiating", "Connecting to the receiver.");
    try {
      await this.offer();
    } catch (error) {
      // A replaced socket takes its peer with it, so a late failure belongs to neither.
      if (this.socket === socket) this.fail(error instanceof DOMException ? undefined : error);
    }
  }

  private beginRecovery() {
    this.setPhase("reconnecting", "Reconnecting to the receiver.");
    this.disconnectTimer ??= setTimeout(() => {
      if (this.resumeSent || this.socket === this.requestSocket) this.send({ type: "stop" });
      this.requirePairAgain("Could not reconnect to the receiver.");
    }, recoveryTimeout);
  }

  private reconnect(delay: boolean) {
    if (this.stream?.getVideoTracks()[0]?.readyState === "ended") return this.stop();
    this.closeSocket();
    // The browser may complete another report after closing the peer.
    if (this.peer) void this.readStats(this.peer);
    this.closePeer();
    this.beginRecovery();
    if (delay) this.retryTimer = setTimeout(() => this.dial(true), 1_000);
    else this.dial(true);
  }

  private clearRecovery() {
    clearTimeout(this.disconnectTimer);
    this.disconnectTimer = undefined;
    clearTimeout(this.retryTimer);
    this.retryTimer = undefined;
  }

  private closeSocket() {
    const socket = this.socket;
    this.socket = undefined;
    this.resumeChallenge = undefined;
    this.resumeSent = false;
    this.resumeVerification = undefined;
    this.pairing = undefined;
    if (socket !== this.requestSocket) socket?.close();
  }

  private closePreviousRequestSocket() {
    const socket = this.requestSocket;
    this.requestSocket = undefined;
    if (socket !== this.socket) socket?.close();
  }

  private closePeer() {
    const peer = this.peer;
    this.peer = undefined;
    this.proposal = this.nextUpdate = this.configuration = undefined;
    this.localIce = undefined;
    this.remoteIce = undefined;
    this.pauseStats();
    peer?.close();
  }

  private forgetResume() {
    this.resumeSecret?.fill(0);
    this.resumeSecret = undefined;
  }

  private requirePairAgain(message: string) {
    this.clearRecovery();
    this.forgetResume();
    if (this.requestSocket === this.socket) this.requestSocket = undefined;
    this.closeSocket();
    this.closePeer();
    this.setPhase("pair-again", message);
  }

  private resumeRejected() {
    this.requirePairAgain("Could not verify the receiver for the previous cast. Pair again to share.");
  }

  private finish(message: string, error?: SenderState["error"]) {
    if (this.closed) return;
    this.closed = true;
    this.clearRecovery();
    this.forgetResume();
    this.closePreviousRequestSocket();
    this.closeSocket();
    this.closePeer();
    this.stream?.getTracks().forEach(track => track.stop());
    this.stream = undefined;
    this.setPhase("idle", message, error);
  }

  private fail(error?: unknown) {
    this.abort(error instanceof Error ? error.message : "Could not start screen sharing.");
  }

  private send(message: ClientMessage, socket = this.socket) {
    if (socket?.readyState !== WebSocket.OPEN) return false;
    const text = JSON.stringify(message);
    if (utf8Length(text) > messageLimit) throw new Error("Could not start screen sharing.");
    socket.send(text);
    return true;
  }

  private showSharingStatus() {
    if (this.closed || this.peer?.connectionState !== "connected") return;
    const audio = this.stream!.getAudioTracks().some(track => track.readyState === "live");
    this.setPhase("sharing", audio ? "Sharing." : "Sharing without audio.");
  }

  private async offer() {
    const stream = this.stream!;
    const audio = stream.getAudioTracks().some(track => track.readyState === "live");
    const configuration = this.configuration = selectMedia(this.capabilities, audio);
    const media_version = configuration.version;
    const peer = new RTCPeerConnection({ iceServers: [], bundlePolicy: "max-bundle" });
    this.peer = peer;
    this.localIce = [];
    this.remoteIce = [];
    this.answered = false;
    for (const track of stream.getTracks()) {
      if (track.readyState === "live") addTrack(peer, track, stream);
    }
    peer.onconnectionstatechange = () => {
      if (this.peer !== peer) return;
      this.pauseStats();
      if (peer.connectionState === "disconnected") this.beginRecovery();
      else if (peer.connectionState === "failed") this.reconnect(this.resumeChallenge !== undefined);
      else if (peer.connectionState === "connected") {
        this.clearRecovery();
        this.startStats(peer);
        this.showSharingStatus();
        void this.reoffer();
      }
    };
    peer.oniceconnectionstatechange = () => {
      if (this.peer === peer && peer.iceConnectionState === "failed") {
        this.reconnect(this.resumeChallenge !== undefined);
      }
    };
    let sentIceEnd = false;
    const signalIce = (candidate: string, mline: number) => {
      if (this.peer !== peer || sentIceEnd) return;
      sentIceEnd = candidate === "";
      const ice: Ice = { type: "ice", mline, candidate };
      if (!this.validIce(ice, this.localIce)) this.fail();
      else if (this.localIce) this.localIce.push(ice);
      else this.send(ice);
    };
    peer.onicecandidate = ({ candidate }) => {
      if (!candidate || candidate.candidate === "") signalIce("", candidate?.sdpMLineIndex ?? 0);
      else if (candidate.sdpMLineIndex != null) signalIce(candidate.candidate, candidate.sdpMLineIndex);
    };
    peer.onicegatheringstatechange = () => {
      if (peer.iceGatheringState === "complete") signalIce("", 0);
    };
    // The browser scales the capture to fit, keeps its aspect ratio, and follows source resizes.
    await scale(stream, configuration);
    if (this.peer !== peer) return;
    const offer = await peer.createOffer();
    if (this.peer !== peer) return;
    const sdp = offer.sdp!;
    this.mediaLines = sdp.match(/^m=/gm)?.length ?? 0;
    await peer.setLocalDescription(offer);
    if (this.peer !== peer) return;
    if (!this.resumeChallenge) {
      if (this.send({ type: "request", media_version, sdp })) this.requestSocket = this.socket;
      return;
    }
    const proof = await this.signResume(resumePayload(this.version, this.resumeChallenge, 0x02, configuration.version, sdp));
    if (this.peer === peer && this.send({ type: "offer", media_version, sdp, proof })) this.releaseLocalIce();
  }

  private async reoffer() {
    const peer = this.peer;
    if (!peer || this.proposal || !this.nextUpdate || this.remoteIce || this.phase !== "sharing") return;
    const update = this.nextUpdate;
    this.nextUpdate = undefined;
    try {
      const configuration = selectMedia(update, this.mediaLines === 2);
      this.proposal = { configuration };
      // Leave the peer stable and capture unchanged until the receiver accepts.
      const offer = await peer.createOffer();
      if (peer !== this.peer) return;
      const sdp = offer.sdp!;
      const proof = this.resumeChallenge
        ? await this.signResume(resumePayload(this.version, this.resumeChallenge, 0x02, configuration.version, sdp)) : undefined;
      if (peer !== this.peer) return;
      this.proposal.offer = offer;
      this.send({ type: "offer", media_version: configuration.version, sdp, proof });
    } catch {
      if (peer === this.peer) this.proposal = undefined;
    }
  }

  private releaseLocalIce() {
    const held = this.localIce!;
    this.localIce = undefined;
    held.forEach(ice => this.send(ice));
  }

  private validIce({ mline, candidate }: Ice, queue: Ice[] = []) {
    return queue.length < iceQueueLimit && mline < this.mediaLines &&
      !candidate.includes("\0") && utf8Length(candidate) <= candidateLimit;
  }

  private resumeKey(usage: KeyUsage) {
    return crypto.subtle.importKey("raw", this.resumeSecret!, { name: "HMAC", hash: "SHA-256" }, false, [usage]);
  }

  private async signResume(payload: Uint8Array<ArrayBuffer>) {
    const mac = await crypto.subtle.sign("HMAC", await this.resumeKey("sign"), payload);
    return Array.from(new Uint8Array(mac), byte => byte.toString(16).padStart(2, "0")).join("");
  }

  private async checkResume(proof: string, payload: Uint8Array<ArrayBuffer>) {
    return crypto.subtle.verify("HMAC", await this.resumeKey("verify"), decodeHex(proof), payload);
  }

  private async receive(socket: WebSocket, data: unknown, resuming: boolean, bootstrap?: number) {
    if (this.socket === socket && this.resumeVerification) {
      await this.resumeVerification;
      if (this.socket !== socket) return;
    }
    let message: ServerMessage;
    try {
      message = parseMessage(data, bootstrap);
    } catch (error) {
      throw error === incompatible ? error : new Error(bootstrap === undefined
        ? invalidMessage
        : connectHint);
    }
    // The previous cast socket can still report that the receiver ended it.
    if (this.socket !== socket && message.type !== "stopped" &&
        message.type !== "error" && message.type !== "access_changed") return;
    if (resuming && this.socket === socket && this.requestSocket !== socket) {
      if (message.type === "busy" && this.resumeSent) return this.reconnect(true);
      if (message.type !== "policy" && message.type !== "resumed") return this.resumeRejected();
    }
    switch (message.type) {
      case "policy": {
        this.capabilities = message;
        this.send({ type: "hello", app_version: __APP_VERSION__ });
        if (this.phase === "connecting") {
          this.version = message.version;
          if (message.require_pin) this.setPhase("pin", "Enter the six-digit PIN from the receiver.");
          else this.pair();
          return;
        }
        if (!resuming || this.phase !== "reconnecting" || !this.resumeSecret || this.resumeChallenge) break;
        this.resumeChallenge = decodeHex(message.challenge);
        const proof = await this.signResume(resumePayload(this.version, this.resumeChallenge, 0x00));
        if (this.socket === socket) this.resumeSent = this.send({ type: "resume", proof });
        return;
      }
      case "capabilities":
        if (!this.peer || !this.configuration) break;
        this.nextUpdate = message;
        return this.reoffer();
      case "rejected":
        if (!this.proposal?.offer) break;
        this.proposal = undefined;
        return this.reoffer();
      case "wrong_pin":
        if (this.phase !== "pairing") break;
        return this.setPhase("pin", "That PIN did not match. Try again.", "wrong-pin");
      case "pin_required":
        if (this.phase !== "pairing") break;
        return this.setPhase("pin", "Enter the six-digit PIN from the receiver.");
      case "access_changed":
        if (!(this.phase === "pair-again" && socket === this.requestSocket) &&
            !["pairing", "ready", "picking", "negotiating", "sharing", "reconnecting"].includes(this.phase)) break;
        this.closePreviousRequestSocket();
        return this.requirePairAgain("The receiver's access settings changed. Pair again to share.");
      case "paired":
        if (this.phase !== "pairing") break;
        this.pairing = message.require_pin ? "pin" : "open";
        if (this.stream) return this.negotiate();
        if (this.picking) return this.setPhase("picking", "Choose what to share.");
        return this.setPhase("ready", "Ready to share.");
      case "busy":
        if (this.requestSocket !== socket || this.resumeSecret || this.phase !== "negotiating") break;
        return this.finish("The receiver is busy. Try again when it is free.");
      case "stopped":
        if (this.requestSocket !== socket) break;
        return this.finish("The receiver stopped sharing.");
      case "error":
        if (this.phase === "pair-again" && socket === this.requestSocket &&
            message.code === "generic" && message.message === recoveryTimeoutMessage) {
          return this.closePreviousRequestSocket();
        }
        return this.finish(errorText(message));
      case "granted":
        if (this.requestSocket !== socket || this.resumeSecret || this.phase !== "negotiating") break;
        this.resumeSecret = decodeHex(message.resume_key);
        return this.releaseLocalIce();
      case "resumed": {
        const challenge = this.resumeChallenge;
        if (this.phase !== "reconnecting" || !challenge || !this.resumeSent || this.peer) break;
        this.resumeVerification = this.checkResume(message.proof, resumePayload(this.version, challenge, 0x01))
          .catch(() => false);
        const valid = await this.resumeVerification;
        if (this.socket !== socket) return;
        this.resumeVerification = undefined;
        if (!valid) return this.resumeRejected();
        this.closePreviousRequestSocket();
        this.requestSocket = socket;
        return this.negotiate();
      }
      case "answer": {
        const peer = this.peer;
        const proposal = this.proposal;
        if (!peer || this.localIce || (this.answered && !proposal?.offer) ||
            message.media_version !== (proposal?.configuration ?? this.configuration)?.version) break;
        this.answered = true;
        const offer = proposal?.offer;
        if (proposal) proposal.offer = undefined;
        if (this.resumeChallenge) {
          const valid = message.proof && await this.checkResume(
            message.proof, resumePayload(this.version, this.resumeChallenge, 0x03, message.media_version, message.sdp),
          );
          if (this.peer !== peer) return;
          if (!valid) {
            this.send({ type: "stop" });
            return this.resumeRejected();
          }
        } else if (message.proof !== undefined) break;
        if (message.sdp.includes("\0") || message.sdp.split(/\r\n|\n|\r/).some(line =>
          line.startsWith("a=candidate:") && utf8Length(line.slice(2)) > candidateLimit
        )) throw new Error(invalidMessage);
        try {
          if (offer) await peer.setLocalDescription(offer);
          if (peer !== this.peer) return;
          await peer.setRemoteDescription({ type: "answer", sdp: message.sdp });
          if (peer !== this.peer) return;
          const tracks = peer.getTransceivers();
          if (tracks.length !== this.mediaLines || tracks.some(t => t.currentDirection !== "sendonly")) {
            throw new Error(invalidMessage);
          }
          if (proposal) {
            await scale(this.stream!, proposal.configuration);
            if (peer !== this.peer) return;
            this.configuration = proposal.configuration;
            this.proposal = undefined;
            return this.reoffer();
          }
        } catch {
          throw new Error(invalidMessage);
        }
        if (this.peer !== peer) return;
        const held = this.remoteIce!;
        this.remoteIce = undefined;
        await Promise.all(held.map(ice => addIce(peer, ice)));
        return this.reoffer();
      }
      case "ice":
        if (!this.peer || this.localIce) break;
        if (!this.validIce(message, this.remoteIce)) throw new Error(invalidMessage);
        if (this.remoteIce) this.remoteIce.push(message);
        else await addIce(this.peer, message);
        return;
    }
    throw new Error("The receiver sent an unexpected message.");
  }
}
