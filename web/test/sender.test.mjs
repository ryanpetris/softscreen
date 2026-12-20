import assert from "node:assert/strict";
import { createHmac } from "node:crypto";
import { setImmediate } from "node:timers/promises";
import { test } from "node:test";
import { Sender } from "../src/sender.ts";

globalThis.__APP_VERSION__ = "0.0.0";
const granted = { type: "granted", resume_key: "01".repeat(32) };
const challenge = "ab".repeat(32);
const connectHint = "Could not connect to the receiver. Try reloading the page.";
const videoSdp = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\n";
const audioSdp = videoSdp + "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n";
const request = { type: "request", media_version: 1, sdp: videoSdp };
const invalidMessage = "The receiver sent an invalid message.";
const reloadHint = "This page is incompatible with the receiver. Reload the page.";

function policy(requirePin, fields) {
  return {
    type: "policy", version: 1, require_pin: requirePin,
    app_version: "0.0.0", media: [{ version: 1, receive_codecs: { video: ["vp8"], audio: ["opus"] } }], challenge, ...fields,
  };
}

function mac(value, direction, sdp = "", version = 1, key = granted.resume_key, mediaVersion = 1) {
  return createHmac("sha256", Buffer.from(key, "hex"))
    .update(Buffer.from([version >> 8, version & 0xff]))
    .update(value, "hex")
    .update(Buffer.from([direction]))
    .update(Buffer.from(direction >= 2 ? [mediaVersion >> 8, mediaVersion & 0xff] : []))
    .update(sdp)
    .digest("hex");
}

function harness(audio = false) {
  const tracks = (audio ? ["video", "audio"] : ["video"]).map(kind => ({
    kind, readyState: "live", stop() { this.readyState = "ended"; },
    async applyConstraints(constraints) { this.constraints = constraints; },
  }));
  const stream = {
    getTracks: () => tracks,
    getVideoTracks: () => tracks.filter(t => t.kind === "video"),
    getAudioTracks: () => tracks.filter(t => t.kind === "audio"),
  };
  const states = [];
  const sent = [];
  const peers = [];
  const sockets = [];
  globalThis.location = { origin: "https://receiver.invalid:8443" };
  navigator.mediaDevices = {
    getDisplayMedia: async options => {
      assert.deepEqual(options, { video: true, audio: true });
      return stream;
    },
  };
  globalThis.WebSocket = class {
    static OPEN = 1;
    readyState = 0;
    messages = [];
    constructor(url, protocols) {
      assert.deepEqual(protocols, ["softscreen.v1"]);
      this.protocol = protocols[0];
      assert.equal(String(url), "wss://receiver.invalid:8443/session");
      sockets.push(this);
    }
    send(data) {
      assert.equal(this.readyState, 1);
      const message = JSON.parse(data);
      if (message.type === "hello") {
        assert.equal(message.app_version, "0.0.0");
        this.hello = message;
        return;
      }
      sent.push(message);
      this.messages.push(message);
      this.onSent?.(message);
    }
    nextSend(type) {
      const next = Promise.withResolvers();
      this.onSent = message => {
        if (message.type !== type) return;
        this.onSent = undefined;
        next.resolve(message);
      };
      return next.promise;
    }
    open() { this.readyState = 1; }
    message(data) { this.raw(JSON.stringify(data)); }
    raw(data) { this.onmessage({ data }); }
    close() { this.readyState = 3; }
    drop() { this.close(); this.onclose(); }
  };
  globalThis.RTCRtpSender = {
    getCapabilities: kind => ({
      codecs: ["video/H264", "video/VP8", "audio/PCMU", "audio/opus"]
        .filter(mime => mime.startsWith(kind)).map(mimeType => ({ mimeType })),
    }),
  };
  globalThis.RTCPeerConnection = class {
    transceivers = [];
    candidates = [];
    connectionState = "new";
    constructor(config) {
      assert.deepEqual(config, { iceServers: [], bundlePolicy: "max-bundle" });
      peers.push(this);
    }
    addTransceiver(track, options) {
      assert.deepEqual(options, { direction: "sendonly", streams: [stream] });
      return { setCodecPreferences: codecs => this.transceivers.push([track.kind, codecs]) };
    }
    getTransceivers() { return this.transceivers.map(() => ({ currentDirection: "sendonly" })); }
    async createOffer() { return { type: "offer", sdp: audio ? audioSdp : videoSdp }; }
    async setLocalDescription() {
      this.onicecandidate({ candidate: { candidate: "local ice", sdpMLineIndex: 0 } });
    }
    async setRemoteDescription(answer) { this.remoteDescription = answer; }
    async addIceCandidate(ice) { assert.ok(this.remoteDescription); this.candidates.push(ice); }
    async getStats() { return new Map(); }
    close() { this.connectionState = "closed"; }
  };
  let onState;
  const sender = new Sender(state => {
    states.push(state);
    onState?.(state);
  });
  function nextPhase(phase) {
    const next = Promise.withResolvers();
    onState = state => {
      if (state.phase !== phase) return;
      onState = undefined;
      next.resolve(state);
    };
    return next.promise;
  }
  return { sender, states, tracks, stream, sent, peers, sockets, nextPhase };
}

function pairRoom({ sender, sockets }, requirePin = false) {
  sender.start();
  const [socket] = sockets;
  socket.open();
  socket.message(policy(requirePin));
  if (requirePin) sender.submitPin("012345");
  socket.message({ type: "paired", require_pin: requirePin });
  return socket;
}

async function requestOpenRoom(session) {
  const socket = pairRoom(session);
  await session.sender.share();
  return socket;
}

test("verifies the PIN before Share and requests the cast with one offer", async () => {
  const { sender, states, tracks, stream, sent, peers, sockets } = harness();
  const capture = Promise.withResolvers();
  let pickerCalls = 0;
  navigator.mediaDevices.getDisplayMedia = () => {
    pickerCalls++;
    return capture.promise;
  };
  sender.start();
  const [socket] = sockets;
  socket.open();
  assert.deepEqual(sent, []);
  socket.message(policy(true));
  await sender.share();
  sender.submitPin("12345");
  assert.equal(pickerCalls, 0);
  assert.deepEqual(sent, []);
  sender.submitPin("101234");
  socket.message({ type: "wrong_pin" });
  assert.equal(states.at(-1).phase, "pin");
  assert.equal(states.at(-1).error, "wrong-pin");
  await sender.share();
  assert.equal(pickerCalls, 0);
  assert.equal(peers.length, 0);
  sender.submitPin("012345");
  assert.deepEqual(sent, [{ type: "pair", pin: "101234" }, { type: "pair", pin: "012345" }]);
  assert.equal(sockets.length, 1);
  assert.equal(pickerCalls, 0);
  socket.message({ type: "paired", require_pin: true });
  assert.equal(states.at(-1).phase, "ready");
  assert.equal(states.at(-1).pairing, "pin");
  const sharing = sender.share();
  assert.equal(pickerCalls, 1);
  assert.equal(states.at(-1).phase, "picking");
  assert.equal(sent.length, 2);
  capture.resolve(stream);
  await sharing;
  assert.deepEqual(sent.at(-1), request);
  assert.equal(states.at(-1).phase, "negotiating");
  assert.equal(peers.length, 1);
  socket.message(granted);
  assert.deepEqual(sent.slice(2), [request, { type: "ice", mline: 0, candidate: "local ice" }]);
  assert.equal(peers.length, 1);
  sender.stop();
  assert.deepEqual(sent.at(-1), { type: "stop" });
  assert.equal(tracks[0].readyState, "ended");
});

test("a PIN required by the current policy blocks an initially open pairing", async () => {
  const { sender, states, sockets, sent } = harness();
  sender.start();
  const [socket] = sockets;
  socket.open();
  socket.message(policy(false));
  assert.deepEqual(sent, [{ type: "pair" }]);
  socket.message({ type: "pin_required" });
  assert.equal(states.at(-1).phase, "pin");
  assert.equal(states.at(-1).error, undefined);
  sender.submitPin("012345");
  socket.message({ type: "paired", require_pin: true });
  await sender.share();
  assert.deepEqual(sent, [{ type: "pair" }, { type: "pair", pin: "012345" }, request]);
  sender.stop();
});

test("an access change during capture selection requires fresh pairing", async () => {
  const session = harness();
  const { sender, states, stream, tracks, sockets, sent, peers } = session;
  const socket = pairRoom(session);
  const capture = Promise.withResolvers();
  navigator.mediaDevices.getDisplayMedia = () => capture.promise;
  const sharing = sender.share();
  socket.message({ type: "access_changed" });
  assert.equal(states.at(-1).hasCapture, false);
  capture.resolve(stream);
  await sharing;
  assert.equal(states.at(-1).phase, "pair-again");
  assert.equal(states.at(-1).hasCapture, true);
  assert.equal(tracks[0].readyState, "live");
  assert.equal(socket.readyState, 3);
  assert.equal(sockets.length, 1);
  assert.deepEqual(sent, [{ type: "pair" }]);
  sender.pairAgain();
  const fresh = sockets[1];
  fresh.open();
  fresh.message(policy(true));
  assert.equal(states.at(-1).phase, "pin");
  sender.submitPin("111111");
  fresh.message({ type: "wrong_pin" });
  assert.equal(states.at(-1).error, "wrong-pin");
  sender.submitPin("012345");
  fresh.message({ type: "paired", require_pin: true });
  assert.equal(states.at(-1).phase, "negotiating");
  await setImmediate();
  assert.deepEqual(sent.slice(1), [
    { type: "pair", pin: "111111" }, { type: "pair", pin: "012345" }, request,
  ]);
  assert.equal(peers.length, 1);
  sender.stop();
  assert.equal(tracks[0].readyState, "ended");
});

for (const requirePin of [false, true]) {
  test(`an access change during ${requirePin ? "a PIN-protected request" : "an open request"} keeps capture`, async () => {
    const session = harness(true);
    const { sender, states, tracks, sockets, sent } = session;
    const socket = pairRoom(session, requirePin);
    await sender.share();
    assert.equal(states.at(-1).phase, "negotiating");
    socket.message({ type: "access_changed" });
    assert.equal(states.at(-1).phase, "pair-again");
    assert.equal(socket.readyState, 3);
    assert.equal(sockets.length, 1);
    assert.ok(tracks.every(track => track.readyState === "live"));
    sender.pairAgain();
    const fresh = sockets[1];
    fresh.open();
    fresh.message(policy(true));
    assert.equal(states.at(-1).phase, "pin");
    sender.stop();
    assert.equal(states.at(-1).phase, "idle");
    assert.equal(fresh.readyState, 3);
    assert.deepEqual(sent, [requirePin ? { type: "pair", pin: "012345" } : { type: "pair" }, { type: "request", media_version: 1, sdp: audioSdp }]);
    assert.ok(tracks.every(track => track.readyState === "ended"));
  });
}

test("receiver access changes take effect after the browser peer reports connected", async () => {
  const session = harness(false);
  const { sender, states, tracks, peers } = session;
  const socket = await requestOpenRoom(session);
  socket.message(granted);
  await setImmediate();
  const [peer] = peers;
  peer.connectionState = "connected";
  peer.onconnectionstatechange();
  assert.equal(states.at(-1).phase, "sharing");

  socket.message({ type: "access_changed" });
  assert.equal(states.at(-1).phase, "pair-again");
  assert.equal(peer.connectionState, "closed");
  assert.ok(tracks.every(track => track.readyState === "live"));
  sender.stop();
  assert.ok(tracks.every(track => track.readyState === "ended"));
});

test("an access change before the request discards the pending offer and keeps capture", async () => {
  const session = harness(true);
  const { sender, states, tracks, sockets, peers } = session;
  const offer = Promise.withResolvers();
  RTCPeerConnection.prototype.createOffer = () => offer.promise;
  const socket = pairRoom(session);
  const sharing = sender.share();
  await setImmediate();
  assert.equal(states.at(-1).phase, "negotiating");
  socket.message({ type: "access_changed" });
  offer.resolve({ type: "offer", sdp: "stale" });
  await sharing;
  assert.equal(states.at(-1).phase, "pair-again");
  assert.match(states.at(-1).message, /access settings changed/);
  assert.equal(socket.readyState, 3);
  assert.equal(peers[0].connectionState, "closed");
  assert.ok(tracks.every(track => track.readyState === "live"));
  assert.deepEqual(socket.messages, [{ type: "pair" }]);
  RTCPeerConnection.prototype.createOffer = async () => ({ type: "offer", sdp: audioSdp });
  sender.pairAgain();
  const fresh = sockets[1];
  fresh.open();
  fresh.message(policy(true));
  assert.equal(states.at(-1).phase, "pin");
  sender.submitPin("012345");
  fresh.message({ type: "paired", require_pin: true });
  assert.equal(states.at(-1).phase, "negotiating");
  await setImmediate();
  assert.deepEqual(fresh.messages, [{ type: "pair", pin: "012345" }, { type: "request", media_version: 1, sdp: audioSdp }]);
  sender.stop();
  assert.ok(tracks.every(track => track.readyState === "ended"));
});

test("ready reflects the receiver's pairing policy when it changed from PIN to open", () => {
  const { sender, states, sockets } = harness();
  sender.start();
  const [socket] = sockets;
  socket.open();
  socket.message(policy(true));
  sender.submitPin("012345");
  socket.message({ type: "paired", require_pin: false });
  assert.equal(states.at(-1).phase, "ready");
  assert.equal(states.at(-1).pairing, "open");
  sender.stop();
});

test("rejects an unsolicited grant before pairing or a capture request", async () => {
  for (const paired of [false, true]) {
    const session = harness();
    const { sender, states, sockets, sent, peers } = session;
    if (paired) pairRoom(session);
    else {
      sender.start();
      sockets[0].open();
    }
    sockets[0].message(granted);
    await setImmediate();
    assert.equal(states.at(-1).active, false);
    assert.deepEqual(sent, paired ? [{ type: "pair" }] : []);
    assert.deepEqual(peers, []);
  }
});

for (const audio of [false, true]) {
  test(`open session negotiates on one peer with ${audio ? "tab audio" : "video only"}`, async () => {
    const session = harness(audio);
    const { tracks, sent, peers, states } = session;
    const socket = await requestOpenRoom(session);
    assert.deepEqual(sent, [{ type: "pair" }, { type: "request", media_version: 1, sdp: audio ? audioSdp : videoSdp }]);
    assert.equal(states.at(-1).phase, "negotiating");
    socket.message(granted);
    assert.deepEqual(sent.slice(2), [{ type: "ice", mline: 0, candidate: "local ice" }]);
    assert.equal(peers.length, 1);
    const [peer] = peers;
    const codecs = [["video", [{ mimeType: "video/VP8" }]]];
    if (audio) codecs.push(["audio", [{ mimeType: "audio/opus" }]]);
    assert.deepEqual(peer.transceivers, codecs);
    socket.message({ type: "ice", mline: 0, candidate: "early ice" });
    assert.deepEqual(peer.candidates, []);
    socket.message({ type: "answer", media_version: 1, sdp: "remote sdp" });
    await setImmediate();
    socket.message({ type: "ice", mline: 0, candidate: "later ice" });
    assert.deepEqual(peer.candidates.map(c => c.candidate), ["early ice", "later ice"]);
    peer.connectionState = "connected";
    peer.onconnectionstatechange();
    assert.equal(states.at(-1).message, audio ? "Sharing." : "Sharing without audio.");
    tracks[0].onended();
    assert.equal(states.at(-1).active, false);
    assert.ok(tracks.every(t => t.readyState === "ended"));
    assert.equal(peer.connectionState, "closed");
    assert.deepEqual(sent.at(-1), { type: "stop" });
  });
}

for (const completion of ["empty candidate", "null candidate", "gathering complete"]) {
  test(`sends one bundled ICE end marker for ${completion}, after the grant`, async () => {
    const session = harness(true);
    const { sender, sent, peers } = session;
    RTCPeerConnection.prototype.setLocalDescription = async function () {
      this.onicecandidate({ candidate: { candidate: "local ice", sdpMLineIndex: 0 } });
      if (completion === "empty candidate") {
        this.onicecandidate({ candidate: { candidate: "", sdpMLineIndex: 0 } });
      } else if (completion === "null candidate") {
        this.onicecandidate({ candidate: null });
      } else {
        this.iceGatheringState = "complete";
        this.onicegatheringstatechange();
      }
    };
    const socket = await requestOpenRoom(session);
    socket.message(granted);
    await setImmediate();
    const expected = [
      { type: "pair" },
      { type: "request", media_version: 1, sdp: audioSdp },
      { type: "ice", mline: 0, candidate: "local ice" },
      { type: "ice", mline: 0, candidate: "" },
    ];
    assert.deepEqual(sent, expected);
    const [peer] = peers;
    peer.iceGatheringState = "complete";
    peer.onicegatheringstatechange();
    peer.onicecandidate({ candidate: null });
    assert.deepEqual(sent, expected);
    sender.stop();
  });
}

test("a brief media disconnect recovers and a sustained disconnect keeps capture until Stop", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const session = harness();
  const { sockets, peers, states, tracks } = session;
  const socket = await requestOpenRoom(session);
  socket.message(granted);
  await setImmediate();
  const [peer] = peers;
  const state = value => {
    peer.connectionState = value;
    peer.onconnectionstatechange();
  };
  state("connected");
  state("disconnected");
  t.mock.timers.tick(29_999);
  assert.equal(tracks[0].readyState, "live");
  state("connected");
  t.mock.timers.tick(30_000);
  assert.equal(states.at(-1).message, "Sharing without audio.");
  state("disconnected");
  t.mock.timers.tick(30_000);
  assert.equal(states.at(-1).phase, "pair-again");
  assert.equal(tracks[0].readyState, "live");
  assert.deepEqual(socket.messages.at(-1), { type: "stop" });
  assert.equal(sockets[0].readyState, 3);
  session.sender.stop();
  assert.equal(tracks[0].readyState, "ended");
});

test("receiver replies release capture and allow another request", async () => {
  for (const [message, text] of [
    [{ type: "busy", reason: "active_session" }, /busy/],
    [{ type: "stopped" }, /stopped/],
    [{ type: "busy", reason: "future_reason" }, /busy/],
    [{ type: "error", code: "generic", message: "Decoder unavailable." }, /^Decoder unavailable\.$/],
    [{ type: "error", code: "future_code", message: "Raw detail." }, /^The receiver could not complete the cast\.$/],
  ]) {
    const session = harness();
    const { states, tracks, sockets } = session;
    const socket = await requestOpenRoom(session);
    socket.message(message);
    assert.equal(states.at(-1).active, false);
    assert.match(states.at(-1).message, text);
    assert.equal(tracks[0].readyState, "ended");
    assert.equal(sockets[0].readyState, 3);
  }
});

test("an incompatible offer ends the cast and releases capture", async () => {
  const session = harness(true);
  const { states, tracks, peers, sockets } = session;
  const socket = await requestOpenRoom(session);
  const message = "Incompatible cast. The receiver does not support the video or audio format.";
  socket.message({ type: "error", code: "incompatible_format", message: "Receiver text." });

  assert.equal(states.at(-1).phase, "idle");
  assert.equal(states.at(-1).message, message);
  assert.ok(tracks.every(track => track.readyState === "ended"));
  assert.equal(peers[0].connectionState, "closed");
  assert.equal(socket.readyState, 3);

  socket.drop();
  assert.equal(states.at(-1).message, message);
  assert.equal(sockets.length, 1);
});

test("picker cancellation keeps the paired socket and allows Share again", async () => {
  const session = harness();
  const { sender, states, sockets, sent } = session;
  pairRoom(session);
  navigator.mediaDevices.getDisplayMedia = async () => { throw new DOMException("", "NotAllowedError"); };
  await sender.share();
  assert.equal(states.at(-1).phase, "ready");
  assert.equal(states.at(-1).pairing, "open");
  assert.equal(states.at(-1).error, "picker-canceled");
  assert.match(states.at(-1).message, /denied/);
  assert.deepEqual(sent, [{ type: "pair" }]);
  assert.equal(sockets[0].readyState, WebSocket.OPEN);
  navigator.mediaDevices.getDisplayMedia = async () => session.stream;
  await sender.share();
  assert.equal(states.at(-1).phase, "negotiating");
  assert.deepEqual(sent.at(-1), request);
  sender.stop();
});

test("releases capture returned after Stop", async () => {
  const session = harness();
  const { sender, states, tracks, stream, sent } = session;
  const socket = pairRoom(session);
  const capture = Promise.withResolvers();
  navigator.mediaDevices.getDisplayMedia = () => capture.promise;
  const sharing = sender.share();
  sender.stop();
  capture.resolve(stream);
  await sharing;
  assert.equal(states.at(-1).active, false);
  assert.equal(tracks[0].readyState, "ended");
  assert.equal(socket.readyState, 3);
  assert.deepEqual(sent, [{ type: "pair" }]);
});

test("Stop cancels an open request before the grant arrives", async () => {
  const session = harness();
  const { sender, states, peers, sent, tracks } = session;
  const socket = await requestOpenRoom(session);
  sender.stop();
  socket.message(granted);
  assert.equal(states.at(-1).phase, "idle");
  assert.equal(tracks[0].readyState, "ended");
  assert.equal(peers[0].connectionState, "closed");
  assert.deepEqual(sent, [{ type: "pair" }, request, { type: "stop" }]);
});

test("Stop while the offer is being built sends nothing to the receiver", async () => {
  const session = harness();
  const { sender, sent, states, tracks } = session;
  const offer = Promise.withResolvers();
  RTCPeerConnection.prototype.createOffer = () => offer.promise;
  pairRoom(session);
  const sharing = sender.share();
  await setImmediate();
  assert.equal(states.at(-1).hasCapture, true);
  sender.stop();
  offer.reject(new Error("The peer closed."));
  await sharing;
  assert.equal(states.at(-1).message, "");
  assert.equal(tracks[0].readyState, "ended");
  assert.deepEqual(sent, [{ type: "pair" }]);
});

async function startCast(session) {
  const socket = await requestOpenRoom(session);
  socket.message(granted);
  await setImmediate();
  const [firstPeer] = session.peers;
  firstPeer.connectionState = "connected";
  firstPeer.onconnectionstatechange();
  return socket;
}

async function redial(session) {
  const socket = await startCast(session);
  const [firstPeer] = session.peers;
  socket.drop();
  assert.equal(firstPeer.connectionState, "closed");
  assert.equal(session.states.at(-1).phase, "reconnecting");
  assert.equal(session.tracks[0].readyState, "live");
  const replacement = session.sockets[1];
  replacement.open();
  const before = session.sent.length;
  firstPeer.onicecandidate({ candidate: { candidate: "stale ice", sdpMLineIndex: 0 } });
  assert.equal(session.sent.length, before);
  return replacement;
}

async function resumeWithPolicy(socket, fields) {
  const proof = socket.nextSend("resume");
  socket.message(policy(true, fields));
  assert.deepEqual(await proof, { type: "resume", proof: mac(challenge, 0x00) });
}

test("stats keep the cast's total over reconnects and count late reports once", async t => {
  t.mock.timers.enable({ apis: ["setInterval", "setTimeout"] });
  const session = harness();
  const { sender, peers, sockets, states } = session;
  const socket = await startCast(session);
  const reports = [];
  RTCPeerConnection.prototype.getStats = function () {
    // A closed peer has no counters.
    assert.notEqual(this.connectionState, "closed");
    const report = Promise.withResolvers();
    reports.push(report);
    return report.promise;
  };
  const sent = (timestamp, bytesSent) => new Map([
    ["video", { id: "video", type: "outbound-rtp", kind: "video", ssrc: 1, timestamp, bytesSent }],
  ]);
  const shown = () => {
    const { bytes, bitrate, video } = states.at(-1).stats;
    return [bytes, bitrate, video !== undefined];
  };
  const tick = async (...report) => {
    t.mock.timers.tick(1_000);
    if (report.length) reports.at(-1).resolve(sent(...report));
    await setImmediate();
  };
  const [peer] = peers;
  const state = value => {
    peer.connectionState = value;
    peer.onconnectionstatechange();
  };

  await tick(1_000, 1_000);
  assert.deepEqual(shown(), [1_000, undefined, true]);
  // A slow report holds back the next one, and a failed one changes nothing.
  await tick();
  await tick();
  assert.equal(reports.length, 2);
  reports[1].reject(new Error());
  await setImmediate();
  await tick(3_000, 2_000);
  assert.deepEqual(shown(), [2_000, 4_000, true]);

  // The same peer can come back while a report from before the disconnect is pending. It counts
  // toward the total but not toward a bitrate.
  await tick();
  state("disconnected");
  assert.deepEqual(shown(), [2_000, undefined, false]);
  state("connected");
  reports.at(-1).resolve(sent(4_000, 2_500));
  await setImmediate();
  assert.deepEqual(shown(), [2_500, undefined, false]);
  await tick(5_000, 3_000);
  assert.deepEqual(shown(), [3_000, undefined, true]);

  // The final report of a replaced peer is requested before it closes and nothing waits for it.
  async function reconnect(from) {
    from.drop();
    assert.equal(peers.at(-1).connectionState, "closed");
    // A socket that resumed the cast is redialed after a delay.
    t.mock.timers.tick(1_000);
    const to = sockets.at(-1);
    to.open();
    await resumeWithPolicy(to);
    const offered = to.nextSend("offer");
    to.message({ type: "resumed", proof: mac(challenge, 0x01) });
    await offered;
    assert.equal(states.at(-1).phase, "negotiating");
    return to;
  }
  await tick();
  const periodic = reports.at(-1);
  const second = await reconnect(socket);
  const final = reports.at(-1);
  assert.notEqual(final, periodic);
  assert.deepEqual(shown(), [3_000, undefined, false]);
  const connected = () => {
    peers.at(-1).connectionState = "connected";
    peers.at(-1).onconnectionstatechange();
  };
  connected();
  await tick(7_000, 500);
  assert.deepEqual(shown(), [3_500, undefined, true]);
  // It can arrive while the next peer runs, before an older report, and changes no measurement.
  final.resolve(sent(6_500, 3_400));
  await setImmediate();
  assert.deepEqual(shown(), [3_900, undefined, true]);
  periodic.resolve(sent(6_000, 3_200));
  await setImmediate();
  assert.deepEqual(shown(), [3_900, undefined, true]);
  await tick(8_000, 1_500);
  assert.deepEqual(shown(), [4_900, 8_000, true]);

  // The final report can fail, and it is the only one of a peer that lasts less than an interval.
  const third = await reconnect(second);
  reports.at(-1).reject(new Error());
  await setImmediate();
  assert.deepEqual(shown(), [4_900, undefined, false]);
  connected();
  const replacement = await reconnect(third);
  reports.at(-1).resolve(sent(9_000, 100));
  await setImmediate();
  assert.deepEqual(shown(), [5_000, undefined, false]);

  // One more is pending when the cast ends.
  connected();
  await tick();
  const stale = reports.at(-1);

  // Pairing again starts a new cast at the receiver even if capture stays open.
  const pairAgain = session.nextPhase("pair-again");
  replacement.message({ type: "access_changed" });
  await pairAgain;
  sender.pairAgain();
  assert.equal(states.at(-1).stats, undefined);
  const fresh = sockets[4];
  fresh.open();
  fresh.message(policy(false));
  fresh.message({ type: "paired", require_pin: false });
  await setImmediate();
  fresh.message(granted);
  stale.resolve(sent(10_000, 9_000));
  await setImmediate();
  assert.equal(states.at(-1).stats, undefined);
  connected();
  await tick(11_000, 400);
  assert.deepEqual(shown(), [400, undefined, true]);

  await tick();
  sender.stop();
  const updates = states.length;
  reports.at(-1).resolve(sent(12_000, 9_000));
  await tick();
  assert.equal(states.length, updates);
  assert.equal(states.at(-1).stats, undefined);
});

test("ICE failure before the signaling close starts a single redial with live capture", async () => {
  const session = harness(true);
  const { sender, peers, sockets, states, tracks } = session;
  const socket = await startCast(session);
  const [peer] = peers;
  peer.iceConnectionState = "failed";
  peer.oniceconnectionstatechange();
  assert.equal(peer.connectionState, "closed");
  assert.equal(socket.readyState, WebSocket.OPEN);
  assert.equal(states.at(-1).phase, "reconnecting");
  assert.ok(tracks.every(track => track.readyState === "live"));
  assert.equal(sockets.length, 2);
  socket.drop();
  peer.onconnectionstatechange();
  assert.equal(sockets.length, 2);
  const fresh = sockets[1];
  fresh.open();
  await resumeWithPolicy(fresh);
  sender.stop();
  assert.equal(fresh.readyState, 3);
  assert.equal(states.at(-1).phase, "idle");
  assert.ok(tracks.every(track => track.readyState === "ended"));
  assert.deepEqual(fresh.messages.map(message => message.type), ["resume", "stop"]);
});

for (const proofSent of [false, true]) {
  test(`Stop during ICE recovery reaches the old socket ${proofSent ? "and the resume socket" : "before Resume is sent"}`, async () => {
    const session = harness();
    const { sender, peers, sockets, states, tracks } = session;
    const original = await startCast(session);
    const [peer] = peers;
    peer.iceConnectionState = "failed";
    peer.oniceconnectionstatechange();
    const fresh = sockets[1];
    fresh.open();
    if (proofSent) await resumeWithPolicy(fresh);
    else fresh.message(policy(true));
    sender.stop();
    await setImmediate();
    assert.deepEqual(original.messages.at(-1), { type: "stop" });
    assert.deepEqual(fresh.messages.map(message => message.type), proofSent ? ["resume", "stop"] : []);
    assert.equal(original.readyState, 3);
    assert.equal(fresh.readyState, 3);
    assert.equal(states.at(-1).phase, "idle");
    assert.equal(tracks[0].readyState, "ended");
  });
}

test("End cast still reaches the original socket after a redial is rejected", async () => {
  const session = harness();
  const { sender, peers, sockets, states, tracks } = session;
  const original = await startCast(session);
  const [peer] = peers;
  peer.iceConnectionState = "failed";
  peer.oniceconnectionstatechange();
  const fresh = sockets[1];
  fresh.open();
  await resumeWithPolicy(fresh);
  fresh.message({ type: "stopped" });
  assert.equal(states.at(-1).phase, "pair-again");
  assert.equal(tracks[0].readyState, "live");
  assert.equal(original.readyState, WebSocket.OPEN);
  sender.stop();
  assert.deepEqual(original.messages.at(-1), { type: "stop" });
  assert.deepEqual(fresh.messages.map(message => message.type), ["resume"]);
  assert.equal(tracks[0].readyState, "ended");
});

for (const [reply, message, phase, capture] of [
  [{ type: "stopped" }, "The receiver stopped sharing.", "idle", "ended"],
  [{ type: "error", code: "generic", message: "Media stopped." }, "Media stopped.", "idle", "ended"],
  [{ type: "error", code: "generic", message: "Lost the connection to the sender. " }, "Lost the connection to the sender. ", "idle", "ended"],
  [{ type: "error", code: "future", message: "Lost the connection to the sender." }, "The receiver could not complete the cast.", "idle", "ended"],
  [{ type: "access_changed" }, "The receiver's access settings changed. Pair again to share.", "pair-again", "live"],
]) {
  test(`an original ${reply.type} survives close after a rejected redial`, async () => {
    const session = harness();
    const { peers, sockets, states, tracks, sender } = session;
    const original = await startCast(session);
    peers[0].iceConnectionState = "failed";
    peers[0].oniceconnectionstatechange();
    const fresh = sockets[1];
    fresh.open();
    await resumeWithPolicy(fresh);
    fresh.message({ type: "error", code: "generic", message: "The receiver has no matching cast." });
    assert.equal(states.at(-1).phase, "pair-again");

    original.message(reply);
    original.drop();
    assert.equal(states.at(-1).phase, phase);
    assert.equal(states.at(-1).message, message);
    assert.equal(tracks[0].readyState, capture);
    assert.ok(original.messages.every(frame => frame.type !== "stop"));
    sender.stop();
  });
}

test("a timeout from the original socket keeps capture after a rejected redial", async () => {
  const session = harness();
  const { sender, peers, sockets, states, tracks } = session;
  const original = await startCast(session);
  peers[0].iceConnectionState = "failed";
  peers[0].oniceconnectionstatechange();
  const fresh = sockets[1];
  fresh.open();
  await resumeWithPolicy(fresh);
  fresh.message({ type: "error", code: "generic", message: "The previous cast cannot be resumed." });
  assert.equal(states.at(-1).phase, "pair-again");

  original.raw('{"message":"Lost the connection to the \\u0073ender.","code":"generic","type":"error"}');
  assert.equal(states.at(-1).phase, "pair-again");
  assert.equal(tracks[0].readyState, "live");
  assert.equal(original.readyState, 3);
  sender.stop();
  assert.equal(tracks[0].readyState, "ended");
});

test("an expired recovery stops an in-flight resume on its candidate socket", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const session = harness();
  const { sender, tracks, states } = session;
  const candidate = await redial(session);
  await resumeWithPolicy(candidate);
  t.mock.timers.tick(30_000);
  assert.equal(states.at(-1).phase, "pair-again");
  assert.deepEqual(candidate.messages.map(message => message.type), ["resume", "stop"]);
  assert.equal(candidate.readyState, 3);
  assert.equal(tracks[0].readyState, "live");
  sender.stop();
});

test("ICE failure does not redial when the capture track has already ended", async () => {
  const session = harness(true);
  const { peers, sockets, states, tracks, sent } = session;
  await startCast(session);
  const [peer] = peers;
  tracks[0].readyState = "ended";
  peer.iceConnectionState = "failed";
  peer.oniceconnectionstatechange();
  assert.equal(states.at(-1).phase, "idle");
  assert.ok(tracks.every(track => track.readyState === "ended"));
  assert.equal(sockets.length, 1);
  assert.deepEqual(sent.at(-1), { type: "stop" });
});

test("redial resumes the same cast with challenge proofs and an authenticated media peer", async () => {
  const session = harness();
  const { peers, sent, states, tracks } = session;
  const socket = await redial(session);
  assert.equal(sent.filter(m => m.type === "resume").length, 0);
  await resumeWithPolicy(socket);
  assert.equal(peers.length, 1);
  const offer = socket.nextSend("offer");
  socket.message({ type: "resumed", proof: mac(challenge, 0x01) });
  assert.deepEqual(await offer, { type: "offer", media_version: 1, sdp: videoSdp, proof: mac(challenge, 0x02, videoSdp) });
  const peer = peers[1];
  const applied = Promise.withResolvers();
  peer.setRemoteDescription = answer => {
    peer.remoteDescription = answer;
    applied.resolve(answer);
  };
  const sdp = "v=0\r\na=fingerprint:sha-256 AA:BB\r\n";
  socket.message({ type: "answer", media_version: 1, sdp, proof: mac(challenge, 0x03, sdp) });
  assert.deepEqual(await applied.promise, { type: "answer", sdp });
  peer.connectionState = "connected";
  peer.onconnectionstatechange();
  assert.equal(states.at(-1).phase, "sharing");
  assert.equal(sent.filter(m => m.type === "request").length, 1);
  assert.ok(!JSON.stringify(sent).includes(granted.resume_key));
  socket.message({ type: "stopped" });
  assert.equal(states.at(-1).phase, "idle");
  assert.equal(states.at(-1).message, "The receiver stopped sharing.");
  assert.equal(tracks[0].readyState, "ended");
});

for (const valid of [true, false]) {
  test(`Stopped arriving during ${valid ? "valid" : "failed"} resume verification waits for the result`, async t => {
    const session = harness();
    const { sender, states, tracks, nextPhase } = session;
    const socket = await redial(session);
    await resumeWithPolicy(socket);
    const { checking, release } = holdVerification(t);
    socket.message({ type: "resumed", proof: mac(challenge, valid ? 0x01 : 0x00) });
    socket.message({ type: "stopped" });
    socket.drop();
    await checking;
    assert.equal(states.at(-1).phase, "reconnecting");
    assert.equal(tracks[0].readyState, "live");
    const done = nextPhase(valid ? "idle" : "pair-again");
    release();
    if (valid) {
      assert.equal((await done).message, "The receiver stopped sharing.");
      assert.equal(tracks[0].readyState, "ended");
    } else {
      assert.match((await done).message, /Could not verify the receiver/);
      assert.equal(tracks[0].readyState, "live");
      sender.stop();
    }
  });
}

test("a Busy resume reply retries on a new socket without pairing or dropping capture", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const session = harness();
  const { sender, sockets, tracks, peers, sent, states } = session;
  const reconnect = await redial(session);
  await resumeWithPolicy(reconnect);
  reconnect.message({ type: "busy", reason: "request_queue_full" });
  assert.equal(reconnect.readyState, 3);
  assert.equal(sockets.length, 2);
  assert.equal(states.at(-1).phase, "reconnecting");
  assert.equal(tracks[0].readyState, "live");
  t.mock.timers.tick(999);
  assert.equal(sockets.length, 2);
  t.mock.timers.tick(1);
  const fresh = sockets[2];
  fresh.open();
  await resumeWithPolicy(fresh);
  const offer = fresh.nextSend("offer");
  fresh.message({ type: "resumed", proof: mac(challenge, 0x01) });
  await offer;
  assert.equal(peers.length, 2);
  assert.equal(sent.filter(m => m.type === "request").length, 1);
  sender.stop();
  assert.deepEqual(sent.at(-1), { type: "stop" });
});

test("unverified terminal or unusable replies keep capture and require explicit Pair again", async () => {
  for (const message of [
    { type: "stopped" },
    { type: "error", code: "generic", message: "The receiver stopped sharing." },
    { type: "access_changed" },
    policy(true, { challenge: undefined }),
    { type: "resumed", proof: "invalid" },
    granted,
  ]) {
    const session = harness();
    const { sender, sockets, tracks, peers, sent, nextPhase } = session;
    const replacement = await redial(session);
    const before = sent.length;
    const needsPair = nextPhase("pair-again");
    replacement.message(message);
    assert.equal((await needsPair).message, connectHint);
    assert.equal(sent.length, before);
    assert.equal(replacement.readyState, 3);
    assert.equal(sockets.length, 2);
    assert.equal(peers.length, 1);
    assert.equal(tracks[0].readyState, "live");
    sender.stop();
    assert.equal(tracks[0].readyState, "ended");
  }
});

for (const rejection of ["unknown cast", "forged resume", "substituted SDP", "unsigned SDP"]) {
  test(`holds capture without sending media after ${rejection}`, async () => {
    const session = harness();
    const { sender, tracks, peers, sockets, sent, states, nextPhase } = session;
    const socket = await redial(session);
    await resumeWithPolicy(socket);
    const needsPair = nextPhase("pair-again");
    if (rejection === "unknown cast") {
      socket.message({ type: "error", code: "generic", message: "The previous cast cannot be resumed." });
    } else if (rejection === "forged resume") {
      socket.message({ type: "resumed", proof: mac(challenge, 0x00) });
    } else {
      const offer = socket.nextSend("offer");
      socket.message({ type: "resumed", proof: mac(challenge, 0x01) });
      await offer;
      socket.message({
        type: "answer", media_version: 1, sdp: "replacement fingerprint",
        proof: rejection === "substituted SDP" ? mac(challenge, 0x03, "original fingerprint") : undefined,
      });
    }
    await needsPair;
    assert.equal(socket.readyState, 3);
    assert.equal(tracks[0].readyState, "live");
    assert.ok(peers.every(peer => peer.connectionState === "closed" && !peer.remoteDescription));
    assert.equal(sockets.length, 2);
    const verified = rejection.endsWith("SDP");
    assert.equal(socket.messages.some(message => message.type === "stop"), verified);
    if (rejection === "unknown cast") {
      sender.pairAgain();
      const fresh = sockets[2];
      fresh.open();
      fresh.message(policy(false));
      assert.deepEqual(sent.at(-1), { type: "pair" });
      fresh.message({ type: "paired", require_pin: false });
      assert.equal(states.at(-1).phase, "negotiating");
      await setImmediate();
      assert.deepEqual(sent.at(-1), request);
      assert.equal(peers.length, 2);
      fresh.message(granted);
      assert.deepEqual(sent.at(-1), { type: "ice", mline: 0, candidate: "local ice" });
    }
    sender.stop();
    assert.equal(tracks[0].readyState, "ended");
  });
}

test("Busy and transport loss share one recovery deadline and Stop releases the held capture", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const session = harness();
  const { sender, sockets, tracks, states, sent } = session;
  const reconnect = await redial(session);
  await resumeWithPolicy(reconnect);
  t.mock.timers.tick(27_999);
  reconnect.message({ type: "busy", reason: "request_queue_full" });
  reconnect.drop();
  assert.equal(sockets.length, 2);
  t.mock.timers.tick(1_000);
  assert.equal(sockets.length, 3);
  sockets[2].onerror();
  t.mock.timers.tick(1_000);
  assert.equal(sockets.length, 4);
  assert.equal(tracks[0].readyState, "live");
  t.mock.timers.tick(1);
  assert.equal(states.at(-1).phase, "pair-again");
  assert.equal(states.at(-1).message, "Could not reconnect to the receiver.");
  assert.equal(sockets[3].readyState, 3);
  assert.equal(tracks[0].readyState, "live");
  t.mock.timers.tick(30_000);
  assert.equal(sockets.length, 4);
  assert.equal(sent.at(-1).type, "resume");
  sender.pairAgain();
  assert.equal(sockets.length, 5);
  sockets[4].onerror();
  assert.equal(states.at(-1).phase, "pair-again");
  assert.equal(states.at(-1).message, "Could not connect to the receiver. Try reloading the page.");
  assert.equal(tracks[0].readyState, "live");
  t.mock.timers.tick(30_000);
  assert.equal(sockets.length, 5);
  sender.stop();
  assert.equal(tracks[0].readyState, "ended");
  assert.equal(states.at(-1).phase, "idle");
});

test("Stop during reconnect backoff clears the retry and the recovery deadline", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const session = harness(true);
  const { sender, sockets, tracks, states, sent } = session;
  const reconnect = await redial(session);
  reconnect.drop();
  const before = sent.length;
  sender.stop();
  assert.ok(tracks.every(track => track.readyState === "ended"));
  t.mock.timers.tick(30_000);
  assert.equal(states.at(-1).phase, "idle");
  assert.equal(sockets.length, 2);
  assert.equal(sent.length, before);
});

const localCandidate = (candidate, sdpMLineIndex = 0) => ({ candidate: { candidate, sdpMLineIndex } });
const remoteCandidate = (candidate, mline = 0) => ({ type: "ice", mline, candidate });
// The largest candidate in UTF-8, which is shorter than the limit in UTF-16.
const largestCandidate = "é".repeat(4096);

async function resumeCast(session) {
  const socket = await redial(session);
  await resumeWithPolicy(socket);
  return socket;
}

async function failIce(session) {
  const original = await startCast(session);
  session.peers[0].iceConnectionState = "failed";
  session.peers[0].oniceconnectionstatechange();
  const candidate = session.sockets[1];
  candidate.open();
  return { original, candidate };
}

function holdVerification(t) {
  const verify = crypto.subtle.verify.bind(crypto.subtle);
  const checking = Promise.withResolvers();
  const check = Promise.withResolvers();
  t.mock.method(crypto.subtle, "verify", async (...args) => {
    checking.resolve();
    await check.promise;
    return verify(...args);
  });
  return { checking: checking.promise, release: check.resolve };
}

for (const overflow of [false, true]) {
  test(`local candidates wait for the grant ${overflow ? "and a 257th entry ends the cast" : "in a full queue"}`, async () => {
    const session = harness();
    const { peers, sent, states, tracks } = session;
    const socket = await requestOpenRoom(session);
    const [peer] = peers;
    // The harness gathers one candidate, and the end marker takes the last entry.
    for (let index = 1; index < (overflow ? 256 : 255); index++) peer.onicecandidate(localCandidate(`local ${index}`));
    assert.deepEqual(sent, [{ type: "pair" }, request]);
    peer.onicecandidate({ candidate: null });
    if (overflow) {
      assert.deepEqual(sent, [{ type: "pair" }, request, { type: "stop" }]);
      assert.equal(states.at(-1).phase, "idle");
      assert.equal(tracks[0].readyState, "ended");
      assert.equal(peer.connectionState, "closed");
      return;
    }
    socket.message(granted);
    assert.deepEqual(sent.slice(2).map(ice => ice.candidate),
      ["local ice", ...Array.from({ length: 254 }, (_, index) => `local ${index + 1}`), ""]);
    session.sender.stop();
  });

  test(`remote candidates wait for the answer ${overflow ? "and a 257th entry ends the cast" : "in a full queue"}`, async () => {
    const session = harness();
    const { sender, peers, sent, states, tracks } = session;
    const socket = await requestOpenRoom(session);
    const [peer] = peers;
    const applied = Promise.withResolvers();
    peer.setRemoteDescription = async answer => {
      await applied.promise;
      peer.remoteDescription = answer;
    };
    socket.message(granted);
    socket.message({ type: "answer", media_version: 1, sdp: "remote sdp" });
    const held = Array.from({ length: 255 }, (_, index) => `remote ${index}`);
    for (const candidate of held) socket.message(remoteCandidate(candidate));
    socket.message(remoteCandidate(""));
    if (overflow) {
      socket.message(remoteCandidate("one more"));
      await setImmediate();
      assert.equal(states.at(-1).message, invalidMessage);
      assert.deepEqual(sent.at(-1), { type: "stop" });
      assert.equal(tracks[0].readyState, "ended");
    }
    applied.resolve();
    await setImmediate();
    assert.deepEqual(peer.candidates.map(ice => ice.candidate), overflow ? [] : [...held, ""]);
    sender.stop();
  });
}

for (const [label, candidate, mline] of [
  ["a NUL", "bad\0", 0],
  ["over 8192 bytes of UTF-8", largestCandidate + "a", 0],
  ["an unknown media line", "bad", 1],
]) {
  test(`a candidate with ${label} ends the cast in either direction`, async () => {
    for (const local of [true, false]) {
      const session = harness();
      const { peers, sent, states, tracks } = session;
      const socket = await requestOpenRoom(session);
      socket.message(granted);
      if (local) peers[0].onicecandidate(localCandidate(candidate, mline));
      else socket.message(remoteCandidate(candidate, mline));
      await setImmediate();
      assert.equal(states.at(-1).message, local ? "Could not start screen sharing." : invalidMessage);
      assert.equal(tracks[0].readyState, "ended");
      assert.deepEqual(sent.slice(2), [{ type: "ice", mline: 0, candidate: "local ice" }, { type: "stop" }]);
    }
  });
}

test("a candidate of 8192 UTF-8 bytes on the last media line passes in both directions", async () => {
  const session = harness(true);
  const { sender, peers, sent } = session;
  const socket = await requestOpenRoom(session);
  socket.message(granted);
  peers[0].onicecandidate(localCandidate(largestCandidate, 1));
  assert.deepEqual(sent.at(-1), remoteCandidate(largestCandidate, 1));
  socket.message({ type: "answer", media_version: 1, sdp: "remote sdp" });
  socket.message(remoteCandidate(largestCandidate, 1));
  await setImmediate();
  assert.deepEqual(peers[0].candidates, [{ sdpMLineIndex: 1, candidate: largestCandidate }]);
  sender.stop();
});

test("an embedded candidate follows the same UTF-8 size limit", async () => {
  const candidate = "candidate:" + "a".repeat(8192 - "candidate:".length - 2) + "\u00e9";
  for (const [value, valid] of [[candidate, true], [candidate + "a", false], [candidate.slice(0, -1) + "\0", false]]) {
    const session = harness();
    const socket = await requestOpenRoom(session);
    socket.message(granted);
    socket.message({ type: "answer", media_version: 1, sdp: `v=0\r\na=${value}\r\n` });
    await setImmediate();
    assert.equal(Boolean(session.peers[0].remoteDescription), valid);
    if (!valid) {
      assert.equal(session.states.at(-1).message, invalidMessage);
      assert.deepEqual(session.sent.at(-1), { type: "stop" });
    }
    session.sender.stop();
  }
});

for (const reply of [{ type: "answer", media_version: 1, sdp: "remote sdp" }, remoteCandidate("early")]) {
  test(`${reply.type} before the grant ends the cast with Stop`, async () => {
    const session = harness();
    const { peers, sent, states, tracks } = session;
    const socket = await requestOpenRoom(session);
    socket.message(reply);
    await setImmediate();
    assert.equal(states.at(-1).message, "The receiver sent an unexpected message.");
    assert.ok(!peers[0].remoteDescription);
    assert.equal(tracks[0].readyState, "ended");
    assert.deepEqual(sent, [{ type: "pair" }, request, { type: "stop" }]);
  });
}

test("a grant before the request is sent ends the cast without Stop", async () => {
  const session = harness();
  const { sender, sent, states, tracks } = session;
  const offer = Promise.withResolvers();
  RTCPeerConnection.prototype.createOffer = () => offer.promise;
  const socket = pairRoom(session);
  const sharing = sender.share();
  await setImmediate();
  socket.message(granted);
  offer.resolve({ type: "offer", sdp: videoSdp });
  await sharing;
  assert.equal(states.at(-1).message, "The receiver sent an unexpected message.");
  assert.equal(tracks[0].readyState, "ended");
  assert.deepEqual(sent, [{ type: "pair" }]);
});

test("a second answer ends the cast while the first is being applied", async () => {
  const session = harness();
  const { peers, sent, states } = session;
  const socket = await requestOpenRoom(session);
  let applied = 0;
  peers[0].setRemoteDescription = () => {
    applied++;
    return new Promise(() => {});
  };
  socket.message(granted);
  socket.message({ type: "answer", media_version: 1, sdp: "first" });
  socket.message({ type: "answer", media_version: 1, sdp: "second" });
  await setImmediate();
  assert.equal(applied, 1);
  assert.equal(states.at(-1).message, "The receiver sent an unexpected message.");
  assert.deepEqual(sent.at(-1), { type: "stop" });
});

test("an unusable answer sends Stop and hides the parser diagnostic", async () => {
  const session = harness();
  const { peers, sent, states, tracks } = session;
  const socket = await requestOpenRoom(session);
  peers[0].setRemoteDescription = async () => { throw new Error("The answer was not usable."); };
  socket.message(granted);
  socket.message({ type: "answer", media_version: 1, sdp: "remote sdp" });
  await setImmediate();
  assert.equal(states.at(-1).message, invalidMessage);
  assert.equal(tracks[0].readyState, "ended");
  assert.deepEqual(sent.at(-1), { type: "stop" });
});

test("an unusable ICE candidate sends Stop and hides the parser diagnostic", async () => {
  for (const queued of [true, false]) {
    const session = harness();
    const socket = await requestOpenRoom(session);
    session.peers[0].addIceCandidate = async () => {
      throw new DOMException("ICE engine diagnostic", "OperationError");
    };
    socket.message(granted);
    if (queued) socket.message(remoteCandidate("invalid"));
    socket.message({ type: "answer", media_version: 1, sdp: "remote sdp" });
    if (!queued) {
      await setImmediate();
      socket.message(remoteCandidate("invalid"));
    }
    await setImmediate();
    assert.equal(session.states.at(-1).message, invalidMessage);
    assert.equal(session.tracks[0].readyState, "ended");
    assert.deepEqual(session.sent.at(-1), { type: "stop" });
  }
});

test("a WebRTC offer failure hides the browser diagnostic", async () => {
  const session = harness();
  RTCPeerConnection.prototype.createOffer = async () => {
    throw new DOMException("WebRTC engine diagnostic", "OperationError");
  };
  const socket = await requestOpenRoom(session);
  assert.equal(session.states.at(-1).message, "Could not start screen sharing.");
  assert.deepEqual(socket.messages, [{ type: "pair" }]);
  assert.equal(session.tracks[0].readyState, "ended");
});

test("reattach candidates wait for the verified proof, the signed offer, and the verified answer", async t => {
  const session = harness();
  const { sender, peers } = session;
  const socket = await resumeCast(session);
  const sign = crypto.subtle.sign.bind(crypto.subtle);
  const signing = Promise.withResolvers();
  const signature = Promise.withResolvers();
  t.mock.method(crypto.subtle, "sign", async (...args) => {
    signing.resolve();
    await signature.promise;
    return sign(...args);
  });
  socket.message({ type: "resumed", proof: mac(challenge, 0x01) });
  await signing.promise;
  const [stale, peer] = peers;
  peer.onicecandidate(localCandidate("later ice"));
  stale.onicecandidate(localCandidate("stale ice"));
  stale.iceConnectionState = "failed";
  stale.oniceconnectionstatechange();
  assert.deepEqual(socket.messages.map(message => message.type), ["resume"]);
  const offer = socket.nextSend("offer");
  signature.resolve();
  await offer;
  await setImmediate();
  assert.deepEqual(socket.messages.slice(1), [
    { type: "offer", media_version: 1, sdp: videoSdp, proof: mac(challenge, 0x02, videoSdp) },
    remoteCandidate("local ice"), remoteCandidate("later ice"),
  ]);

  const { checking, release } = holdVerification(t);
  const added = Promise.withResolvers();
  peer.addIceCandidate = async ice => {
    assert.ok(peer.remoteDescription);
    added.resolve(ice);
  };
  socket.message({ type: "answer", media_version: 1, sdp: "remote sdp", proof: mac(challenge, 0x03, "remote sdp") });
  socket.message(remoteCandidate("remote ice"));
  await checking;
  assert.ok(!peer.remoteDescription);
  release();
  assert.deepEqual(await added.promise, { sdpMLineIndex: 0, candidate: "remote ice" });
  assert.deepEqual(stale.candidates, []);
  sender.stop();
});

test("a late offer failure on a replaced peer keeps capture", async () => {
  const session = harness();
  const { sender, states, tracks } = session;
  const offer = Promise.withResolvers();
  RTCPeerConnection.prototype.createOffer = () => offer.promise;
  const socket = pairRoom(session);
  const sharing = sender.share();
  await setImmediate();
  socket.message({ type: "access_changed" });
  offer.reject(new Error("The peer closed."));
  await sharing;
  assert.equal(states.at(-1).phase, "pair-again");
  assert.equal(tracks[0].readyState, "live");
  sender.stop();
});

test("receiver stop during a reattach discards the pending offer", async () => {
  const session = harness();
  const { sent, states, tracks } = session;
  const socket = await resumeCast(session);
  const building = Promise.withResolvers();
  const offer = Promise.withResolvers();
  RTCPeerConnection.prototype.createOffer = () => {
    building.resolve();
    return offer.promise;
  };
  socket.message({ type: "resumed", proof: mac(challenge, 0x01) });
  await building.promise;
  socket.message({ type: "stopped" });
  offer.resolve({ type: "offer", sdp: videoSdp });
  await setImmediate();
  assert.equal(states.at(-1).message, "The receiver stopped sharing.");
  assert.equal(tracks[0].readyState, "ended");
  assert.ok(sent.every(message => message.type !== "offer"));
});

for (const [terminal, phase, message] of [
  [{ type: "stopped" }, "idle", "The receiver stopped sharing."],
  [{ type: "error", code: "generic", message: "Decoder unavailable." }, "idle", "Decoder unavailable."],
  [{ type: "access_changed" }, "pair-again", "The receiver's access settings changed. Pair again to share."],
]) {
  const check = ({ states, tracks, sockets }, dialed) => {
    assert.equal(states.at(-1).phase, phase);
    assert.equal(states.at(-1).message, message);
    assert.equal(tracks[0].readyState, phase === "idle" ? "ended" : "live");
    assert.equal(sockets.length, dialed);
    assert.ok(sockets.every(socket => socket.readyState === 3));
  };

  test(`${terminal.type} followed by Close is final before and after the grant`, async () => {
    for (const grant of [false, true]) {
      const session = harness();
      const socket = await requestOpenRoom(session);
      if (grant) socket.message(granted);
      socket.message(terminal);
      socket.drop();
      check(session, 1);
      session.sender.stop();
      assert.ok(session.sent.every(sent => sent.type !== "stop"));
    }
  });

  test(`${terminal.type} followed by Close is final while the answer proof is verified`, async t => {
    const session = harness();
    const socket = await resumeCast(session);
    const offer = socket.nextSend("offer");
    socket.message({ type: "resumed", proof: mac(challenge, 0x01) });
    await offer;
    const { checking, release } = holdVerification(t);
    socket.message({ type: "answer", media_version: 1, sdp: "remote sdp", proof: mac(challenge, 0x03, "remote sdp") });
    await checking;
    socket.message(terminal);
    socket.drop();
    release();
    await setImmediate();
    check(session, 2);
    assert.ok(!session.peers[1].remoteDescription);
    session.sender.stop();
  });

  test(`${terminal.type} from the original socket is final while a resume proof is verified`, async t => {
    const session = harness();
    const { original, candidate } = await failIce(session);
    await resumeWithPolicy(candidate);
    const { checking, release } = holdVerification(t);
    candidate.message({ type: "resumed", proof: mac(challenge, 0x01) });
    await checking;
    original.message(terminal);
    assert.equal(original.readyState, 3);
    original.drop();
    release();
    await setImmediate();
    check(session, 2);
    assert.equal(session.peers.length, 1);
    session.sender.stop();
  });
}

test("Stop while a resume proof is verified reaches both sockets", async t => {
  const session = harness();
  const { original, candidate } = await failIce(session);
  await resumeWithPolicy(candidate);
  const { checking, release } = holdVerification(t);
  candidate.message({ type: "resumed", proof: mac(challenge, 0x01) });
  await checking;
  session.sender.stop();
  release();
  await setImmediate();
  assert.deepEqual(original.messages.at(-1), { type: "stop" });
  assert.deepEqual(candidate.messages.map(message => message.type), ["resume", "stop"]);
  assert.equal(session.peers.length, 1);
});

for (const [label, reply] of [
  ["a malformed resumed", { type: "resumed", proof: "invalid" }],
  ["an unknown resumed field", { type: "resumed", proof: mac(challenge, 0x01), future: true }],
  ["stopped", { type: "stopped" }],
  ["access_changed", { type: "access_changed" }],
  ["granted", granted],
]) {
  test(`a resume candidate that replies with ${label} leaves the original cast`, async () => {
    const session = harness();
    const { sender, states, tracks, sockets } = session;
    const { original, candidate } = await failIce(session);
    await resumeWithPolicy(candidate);
    candidate.message(reply);
    await setImmediate();
    candidate.drop();
    assert.equal(states.at(-1).phase, "pair-again");
    assert.match(states.at(-1).message, /Could not verify the receiver/);
    assert.deepEqual(candidate.messages.map(message => message.type), ["resume"]);
    assert.equal(sockets.length, 2);
    assert.equal(original.readyState, WebSocket.OPEN);
    assert.ok(original.messages.every(message => message.type !== "stop"));
    assert.equal(tracks[0].readyState, "live");
    original.message({ type: "stopped" });
    assert.equal(states.at(-1).message, "The receiver stopped sharing.");
    assert.equal(tracks[0].readyState, "ended");
    sender.stop();
  });
}

test("a Busy candidate leaves the original socket in charge until the first deadline", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const session = harness();
  const { sender, states, tracks, sockets } = session;
  const { original, candidate } = await failIce(session);
  await resumeWithPolicy(candidate);
  t.mock.timers.tick(20_000);
  candidate.message({ type: "busy", reason: "request_queue_full" });
  candidate.drop();
  assert.equal(original.readyState, WebSocket.OPEN);
  assert.equal(states.at(-1).phase, "reconnecting");
  t.mock.timers.tick(1_000);
  assert.equal(sockets.length, 3);
  t.mock.timers.tick(8_999);
  assert.equal(states.at(-1).phase, "reconnecting");
  t.mock.timers.tick(1);
  assert.equal(states.at(-1).phase, "pair-again");
  assert.equal(tracks[0].readyState, "live");
  assert.deepEqual(candidate.messages.map(message => message.type), ["resume"]);
  assert.equal(original.readyState, WebSocket.OPEN);
  sender.stop();
  assert.deepEqual(original.messages.at(-1), { type: "stop" });
});

const policyFields = JSON.stringify(policy(false)).slice(1);

function errorFrame(bytes) {
  const filler = bytes - JSON.stringify({ type: "error", code: "generic", message: "" }).length;
  return JSON.stringify({ type: "error", code: "generic", message: "é".repeat(filler >> 1) + "a".repeat(filler & 1) });
}

for (const [label, frame, expected] of [
  ["bootstrap unsupported_version", '{"type":"error","code":"unsupported_version","message":"Use v2."}', reloadHint],
  ["a newer selected version with unfamiliar fields", { type: "policy", version: 2, future: true }, reloadHint],
  ["a policy without a version", policy(false, { version: undefined }), connectHint],
  ["a non-integer version", policy(false, { version: "1" }), connectHint],
  ["a decimal version", JSON.stringify(policy(false)).replace('"version":1', '"version":1.0'), connectHint],
  ["a version out of range", policy(false, { version: 65536 }), connectHint],
  ["a duplicate version", '{"version":1,' + policyFields, connectHint],
  ["an escaped duplicate version", '{"type":"policy","version":2,"versio\\u006e":2,"require_pin":false,"receive_codecs":{"video":[],"audio":[]},"challenge":"abababababababababababababababababababababababababababababababab"}', connectHint],
  ["an escaped duplicate type", '{"t\\u0079pe":"error",' + policyFields, connectHint],
  ["a policy without a challenge", policy(false, { challenge: undefined }), connectHint],
  ["a null optional field", policy(false, { display_resolution: null }), connectHint],
  ["an exponent in the media version", JSON.stringify(policy(false)).replace('[{"version":1', '[{"version":1e0'), connectHint],
  ["a zero display width", policy(false, { display_resolution: {width: 0, height: 1} }), connectHint],
  ["a fractional display width", '{"display_resolution":{"width":1.2,"height":9},' + policyFields, connectHint],
  ["an unknown policy field", policy(false, { future: true }), connectHint],
  ["an unknown receive_codecs field", policy(false, { media: [{ version: 1, receive_codecs: { video: [], audio: [], data: [] } }] }), connectHint],
  ["an invalid codec ID", policy(false, { media: [{ version: 1, receive_codecs: { video: ["VP8"], audio: [] } }] }), connectHint],
  ["a duplicate codec ID", policy(false, { media: [{ version: 1, receive_codecs: { video: ["vp8", "vp8"], audio: [] } }] }), connectHint],
  ["a frame other than policy or error", { type: "paired", require_pin: false }, connectHint],
  ["a generic error", { type: "error", code: "generic", message: "Receiver offline." }, connectHint],
]) {
  test(`the first frame ends the session without credentials for ${label}`, async () => {
    const { sender, states, sockets, sent } = harness();
    sender.start();
    const [socket] = sockets;
    socket.open();
    socket.raw(typeof frame === "string" ? frame : JSON.stringify(frame));
    await setImmediate();
    assert.equal(states.at(-1).phase, "idle");
    assert.equal(states.at(-1).message, expected);
    assert.equal(states.at(-1).error, expected === reloadHint ? "version-mismatch" : undefined);
    assert.deepEqual(sent, []);
    assert.equal(socket.readyState, 3);
  });
}

test("a policy with optional capabilities and unknown codec IDs starts pairing", () => {
  const { sender, sockets, sent, states } = harness();
  sender.start();
  sockets[0].open();
  sockets[0].raw('{"type":"policy","version":1,"require_pin":false,"app_version":"1","media":[{"version":1,"receive_codecs":{"video":["av1","vp8"],"audio":[]},"max_resolution":{"width":4294967295,"height":2160}}],"challenge":"abababababababababababababababababababababababababababababababab"}');
  assert.deepEqual(sent, [{ type: "pair" }]);
  assert.equal(states.at(-1).phase, "pairing");
  sender.stop();
});

for (const reply of [{ type: "busy", reason: "active_session" }, { type: "stopped" }]) {
  test(`rejects ${reply.type} while still pairing`, async () => {
    const { sender, sockets, states } = harness();
    sender.start();
    sockets[0].open();
    sockets[0].message(policy(false));
    sockets[0].message(reply);
    await setImmediate();
    assert.equal(states.at(-1).message, "The receiver sent an unexpected message.");
  });
}

test("every offer follows the video limit in the newest policy", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const session = harness(true);
  const { sender, sockets, tracks, peers } = session;
  const limits = [];
  RTCPeerConnection.prototype.createOffer = async () => {
    const { width, height } = tracks[0].constraints;
    assert.deepEqual(width, height);
    limits.push(width.max);
    return { type: "offer", sdp: audioSdp };
  };
  sender.start();
  sockets[0].open();
  sockets[0].message(policy(false, { display_resolution: { width: 8192, height: 8192 } }));
  sockets[0].message({ type: "paired", require_pin: false });
  await sender.share();
  sockets[0].message(granted);
  for (const fields of [{ display_resolution: { width: 4096, height: 4096 } }, { display_resolution: { width: 16384, height: 16384 } }, {}]) {
    sockets.at(-1).drop();
    t.mock.timers.tick(1_000);
    const socket = sockets.at(-1);
    socket.open();
    await resumeWithPolicy(socket, fields);
    const offer = socket.nextSend("offer");
    socket.message({ type: "resumed", proof: mac(challenge, 0x01) });
    await offer;
  }
  sockets.at(-1).message({ type: "access_changed" });
  sender.pairAgain();
  sockets.at(-1).open();
  sockets.at(-1).message(policy(false, { display_resolution: { width: 0xffff_ffff, height: 0xffff_ffff } }));
  sockets.at(-1).message({ type: "paired", require_pin: false });
  await setImmediate();
  assert.deepEqual(limits, [8192, 4096, 16384, 0x7fff_ffff, 0x7fff_ffff]);
  assert.equal(peers.length, 5);
  assert.equal(tracks[1].constraints, undefined);
  sender.stop();
});

test("a one-pixel receiver limit stops the browser before it sends oversized video", async () => {
  const { sender, sockets, states, tracks } = harness();
  sender.start();
  sockets[0].open();
  sockets[0].message(policy(false, { display_resolution: { width: 1, height: 1 } }));
  sockets[0].message({ type: "paired", require_pin: false });
  await sender.share();
  assert.equal(states.at(-1).message, "The receiver's video limit is too small for browser casting.");
  assert.deepEqual(sockets[0].messages, [{ type: "pair" }]);
  assert.equal(tracks[0].readyState, "ended");
});

test("a video limit the browser rejects ends the cast before the request", async () => {
  const session = harness();
  session.tracks[0].applyConstraints = async () => {
    throw new DOMException("Constraint diagnostic", "OverconstrainedError");
  };
  const socket = await requestOpenRoom(session);
  assert.equal(session.states.at(-1).message, "Could not start screen sharing.");
  assert.deepEqual(socket.messages, [{ type: "pair" }]);
  assert.equal(session.tracks[0].readyState, "ended");
});

test("rejects a proof on an initial answer before setting the remote description", async () => {
  const session = harness();
  const socket = await requestOpenRoom(session);
  socket.message(granted);
  await setImmediate();
  socket.message({ type: "answer", media_version: 1, sdp: "v=0", proof: "01".repeat(32) });
  await setImmediate();
  assert.ok(!session.peers[0].remoteDescription);
  assert.equal(session.states.at(-1).message, "The receiver sent an unexpected message.");
  assert.equal(session.tracks[0].readyState, "ended");
});

for (const [label, frame] of [
  ["a duplicate type", '{"type":"paired","type":"paired","require_pin":false}'],
  ["an escaped duplicate type", '{"type":"paired","t\\u0079pe":"paired","require_pin":false}'],
  ["an unknown field", { type: "paired", require_pin: false, future: true }],
  ["an unknown field on a fieldless message", '{"type":"stopped","extra":true}'],
  ["a null answer proof", '{"type":"answer","sdp":"","proof":null}'],
  ["a Busy reply without a reason", { type: "busy" }],
  ["an error without a code", { type: "error", message: "Failed." }],
  ["an error without readable text", { type: "error", code: "generic", message: " " }],
  ["a whitespace-only Unicode error", { type: "error", code: "generic", message: "\u00a0\u0085\u000b\ufeff" }],
  ["an unknown message type", { type: "future" }],
  ["a policy after the first frame", policy(false)],
  ["a lone surrogate", '{"type":"error","code":"generic","message":"\\ud800"}'],
  ["a decimal media-line index", '{"type":"ice","mline":0.0,"candidate":""}'],
  ["a binary frame", new ArrayBuffer(2)],
  ["a frame over 128 KiB of UTF-8", errorFrame(128 * 1024 + 1)],
]) {
  test(`rejects ${label} with a generic failure`, () => {
    const { sender, sockets, sent, states } = harness();
    sender.start();
    const [socket] = sockets;
    socket.open();
    socket.message(policy(false));
    socket.raw(typeof frame === "object" && !(frame instanceof ArrayBuffer) ? JSON.stringify(frame) : frame);
    return setImmediate().then(() => {
      assert.equal(states.at(-1).phase, "idle");
      assert.equal(states.at(-1).message, invalidMessage);
      assert.deepEqual(sent, [{ type: "pair" }]);
    });
  });
}

test("accepts a frame of exactly 128 KiB of UTF-8", () => {
  const { sender, sockets, states } = harness();
  sender.start();
  sockets[0].open();
  sockets[0].message(policy(false));
  const frame = errorFrame(128 * 1024);
  sockets[0].raw(frame);
  assert.equal(states.at(-1).message, JSON.parse(frame).message);
});

test("a request over 128 KiB of UTF-8 is not sent", async () => {
  const session = harness();
  const { states, sent } = session;
  RTCPeerConnection.prototype.createOffer = async () => ({ type: "offer", sdp: "a".repeat(128 * 1024) });
  await requestOpenRoom(session);
  assert.equal(states.at(-1).phase, "idle");
  assert.equal(states.at(-1).message, "Could not start screen sharing.");
  assert.deepEqual(sent, [{ type: "pair" }]);
});

for (const [label, frame, expected] of [
  ["unsupported_version", { type: "error", code: "unsupported_version", message: "Use v2." }, reloadHint],
  ["another selected version", policy(true, { version: 2 }), reloadHint],
  ["a malformed policy", policy(true, { challenge: null }), connectHint],
]) {
  test(`a redial that meets ${label} preserves the original cast`, async () => {
    const session = harness();
    const { sender, states, tracks, peers, sockets } = session;
    const original = await startCast(session);
    peers[0].iceConnectionState = "failed";
    peers[0].oniceconnectionstatechange();
    const candidate = sockets[1];
    candidate.open();
    candidate.message(frame);
    await setImmediate();
    assert.equal(states.at(-1).phase, "pair-again");
    assert.equal(states.at(-1).message, expected);
    assert.deepEqual(candidate.messages, []);
    assert.equal(candidate.readyState, 3);
    assert.equal(original.readyState, WebSocket.OPEN);
    assert.ok(original.messages.every(message => message.type !== "stop"));
    assert.equal(tracks[0].readyState, "live");
    sender.stop();
  });
}

// Shared with the receiver's proof tests: key bytes 32..63, context bytes 0..31, version 1.
const vectorKey = Buffer.from(Array.from({ length: 32 }, (_, index) => 32 + index)).toString("hex");
const vectorContext = Buffer.from(Array.from({ length: 32 }, (_, index) => index)).toString("hex");
const vectorSdp = "v=0\r\n";
const vector = [
  "f22f932334792ad478ae5db7ac3f3680d347173507e29c878d61cf9fd47bde69",
  "7d1fac83f4b3bb68968075e699b9fc60b9a62c10ce1ed2769c0c7f1810779753",
  "22579016dfb9881afcc87d96be87eaa402df3293e3bf54fa4fa21ba6ef6831d0",
  "fac1bb8070cccf1a248d6ccb9f4c77a0adfb012c4399141d3fd04aacc3f5b608",
];

for (const variant of ["the fixed vector", "a wrong-version proof", "a wrong media version", "changed SDP line endings"]) {
  test(`resume with ${variant}`, async () => {
    const session = harness();
    const { sender, peers, states, tracks, nextPhase } = session;
    RTCPeerConnection.prototype.createOffer = async () => ({ type: "offer", sdp: vectorSdp });
    RTCPeerConnection.prototype.setLocalDescription = async () => {};
    const original = await requestOpenRoom(session);
    original.message({ type: "granted", resume_key: vectorKey });
    await setImmediate();
    original.drop();
    const socket = session.sockets[1];
    socket.open();
    const resume = socket.nextSend("resume");
    socket.message(policy(true, { challenge: vectorContext }));
    assert.deepEqual(await resume, { type: "resume", proof: vector[0] });
    const needsPair = nextPhase("pair-again");
    if (variant === "a wrong-version proof") {
      socket.message({ type: "resumed", proof: mac(vectorContext, 0x01, "", 2, vectorKey) });
    } else {
      const offer = socket.nextSend("offer");
      socket.message({ type: "resumed", proof: vector[1] });
      assert.deepEqual(await offer, { type: "offer", media_version: 1, sdp: vectorSdp, proof: vector[2] });
      const applied = Promise.withResolvers();
      peers[1].getTransceivers = () => [];
      peers[1].setRemoteDescription = async answer => applied.resolve(answer);
      const proof = variant === "the fixed vector" ? vector[3] : variant === "a wrong media version"
        ? mac(vectorContext, 0x03, vectorSdp, 1, vectorKey, 2) : mac(vectorContext, 0x03, "v=0\n", 1, vectorKey);
      socket.message({ type: "answer", media_version: 1, sdp: vectorSdp, proof });
      if (variant === "the fixed vector") assert.deepEqual(await applied.promise, { type: "answer", sdp: vectorSdp });
    }
    if (variant !== "the fixed vector") {
      assert.match((await needsPair).message, /Could not verify the receiver/);
      assert.ok(peers.every(peer => !peer.remoteDescription));
    }
    assert.equal(tracks[0].readyState, "live");
    sender.stop();
    assert.equal(states.at(-1).phase, "idle");
  });
}

test("subprotocol mismatch stops before hello or pairing", async () => {
  const { sender, sockets, states, sent } = harness();
  sender.start();
  const [socket] = sockets;
  socket.open();
  socket.protocol = "softscreen.v2";
  socket.message(policy(false));
  await setImmediate();
  assert.equal(states.at(-1).error, "version-mismatch");
  assert.equal(socket.hello, undefined);
  assert.deepEqual(sent, []);
});

test("requested audio cannot be dropped to satisfy another media version", async () => {
  const { sender, sockets, states } = harness(true);
  sender.start();
  const [socket] = sockets;
  socket.open();
  socket.message(policy(false, { media: [
    { version: 2, receive_codecs: { video: ["vp8"], audio: ["opus"] } },
    { version: 1, receive_codecs: { video: ["vp8"], audio: [] } },
  ] }));
  socket.message({ type: "paired", require_pin: false });
  await sender.share();
  assert.match(states.at(-1).message, /Incompatible cast/);
  assert.deepEqual(socket.messages, [{ type: "pair" }]);
});

test("a live offer leaves capture unchanged until accepted", async () => {
  const session = harness(true);
  const { sender, peers, sockets, tracks, states } = session;
  const socket = await requestOpenRoom(session);
  assert.deepEqual(socket.hello, { type: "hello", app_version: "0.0.0" });
  socket.message(granted);
  const answer = { type: "answer", media_version: 1, sdp: "answer" };
  socket.message(answer);
  await setImmediate();
  const [peer] = peers;
  peer.connectionState = "connected";
  peer.onconnectionstatechange();
  const initial = tracks[0].constraints;
  const update = {
    type: "capabilities", display_resolution: { width: 3840, height: 2160 },
    media: [{ ...policy(false).media[0], max_resolution: { width: 2560, height: 4000 } }],
  };
  for (const accepted of [false, true]) {
    const offer = socket.nextSend("offer");
    socket.message(update);
    assert.deepEqual(await offer, { type: "offer", media_version: 1, sdp: audioSdp });
    assert.deepEqual(tracks[0].constraints, initial);
    socket.message(accepted ? answer : { type: "rejected" });
    await setImmediate();
    assert.equal(states.at(-1).phase, "sharing");
    assert.equal(peers.length, 1);
    assert.equal(sockets.length, 1);
    assert.ok(tracks.every(t => t.readyState === "live"));
  }
  assert.deepEqual(tracks[0].constraints, { width: { max: 2560 }, height: { max: 2160 } });
  sender.stop();
});

test("a receiver that declines the audio track cannot start a video-only cast", async () => {
  const session = harness(true);
  const socket = await requestOpenRoom(session);
  session.peers[0].getTransceivers = () => [{ currentDirection: "sendonly" }, { currentDirection: "inactive" }];
  socket.message(granted);
  socket.message({ type: "answer", media_version: 1, sdp: "answer" });
  await setImmediate();
  assert.equal(session.states.at(-1).message, invalidMessage);
  assert.deepEqual(socket.messages.at(-1), { type: "stop" });
});
