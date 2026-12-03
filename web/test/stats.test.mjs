import assert from "node:assert/strict";
import { test } from "node:test";
import { Meter, statsRows } from "../src/stats.ts";

function report(...entries) {
  return new Map([
    { id: "codec-video", type: "codec", mimeType: "video/VP8" },
    { id: "codec-audio", type: "codec", mimeType: "audio/opus" },
    ...entries,
  ].map(entry => [entry.id, entry]));
}

const outbound = (kind, seconds, bytesSent, fields) => ({
  id: `out-${kind}`, type: "outbound-rtp", kind, codecId: `codec-${kind}`, ssrc: kind === "video" ? 1 : 2,
  timestamp: seconds * 1000, bytesSent, headerBytesSent: 7000, ...fields,
});
const peer = {};

function rows(meter, ...entries) {
  const audio = entries.some(entry => entry.type === "outbound-rtp" && entry.kind === "audio");
  meter.record(peer, report(...entries), true, audio);
  return statsRows(meter.stats);
}

test("stats count each track's payload once and join its codec and receiver report", () => {
  const meter = new Meter();
  const size = { frameWidth: 1920, frameHeight: 1080, framesPerSecond: 29.7 };
  assert.deepEqual(rows(meter, outbound("video", 1, 900), outbound("audio", 1, 100)), [
    ["Media Sent", "1.0 kB"],
    ["Video Stream", "VP8"],
    ["Audio Stream", "Opus"],
  ]);
  assert.deepEqual(rows(meter,
    // Either side can name the other.
    outbound("video", 3, 500_900, size),
    { id: "in-video", type: "remote-inbound-rtp", kind: "video", localId: "out-video",
      packetsLost: 10, jitter: 0.002, roundTripTime: 0.0042, bytesReceived: 5000 },
    outbound("audio", 3, 100, { remoteId: "in-audio" }),
    { id: "in-audio", type: "remote-inbound-rtp", kind: "audio", packetsLost: -1, roundTripTime: 0 },
    { id: "transport", type: "transport", bytesSent: 600_000 },
  ), [
    ["Media Sent", "501.0 kB, 2.0 Mbit/s"],
    ["Encoded Video", "1920x1080, 30 fps"],
    ["Video Stream", "VP8, 10 lost, 2.0 ms jitter"],
    ["Audio Stream", "Opus, 0 lost"],
    ["Network RTT", "4.2 ms"],
  ]);
});

test("stats stay hidden until the browser reports an outbound track", () => {
  const meter = new Meter();
  meter.record(peer, report(), true, false);
  meter.record(peer, report(), false, false);
  assert.equal(meter.stats, undefined);
});

test("a missing track keeps the byte total and suppresses the bitrate until two complete reports", () => {
  const meter = new Meter();
  const sent = (audio, ...entries) => {
    meter.record(peer, report(...entries), true, audio);
    return statsRows(meter.stats)[0][1];
  };
  assert.equal(sent(true, outbound("video", 1, 1000), outbound("audio", 1, 1000)), "2.0 kB");
  assert.equal(sent(true, outbound("video", 2, 2000)), "3.0 kB");
  assert.equal(sent(true, outbound("video", 3, 3000), outbound("audio", 3, 3000)), "6.0 kB");
  assert.equal(sent(true, outbound("video", 4, 4000), outbound("audio", 4, 5000)), "9.0 kB, 24.0 kbit/s");
  // A report without any track keeps the total.
  assert.equal(sent(true), "9.0 kB");
  assert.equal(sent(true, outbound("video", 6, 6000), outbound("audio", 6, 5000)), "11.0 kB");
  assert.equal(sent(true, outbound("video", 7, 7000)), "12.0 kB");
  // Audio ends after an incomplete report. A stale audio entry can still add to the byte total.
  assert.equal(sent(false, outbound("video", 8, 8000)), "13.0 kB");
  assert.equal(sent(false, outbound("video", 9, 9000), outbound("audio", 9, 5500)), "14.5 kB, 8.0 kbit/s");
  assert.equal(meter.stats.audio, undefined);
});

test("a new stream of a track adds to the total and replaces the ended one", () => {
  const meter = new Meter();
  const loss = (id, packetsLost) => ({ id: `in-${id}`, type: "remote-inbound-rtp", localId: id, packetsLost });
  const old = (seconds, bytes, fields) => outbound("video", seconds, bytes, { id: "old", ...fields });
  const next = (seconds, bytes) => outbound("video", seconds, bytes, { id: "next", ssrc: 3, codecId: "codec-next" });
  const codec = { id: "codec-next", type: "codec", mimeType: "video/AV1" };
  rows(meter, old(1, 1000), loss("old", 5));
  assert.deepEqual(rows(meter, old(2, 2000), loss("old", 5)), [
    ["Media Sent", "2.0 kB, 8.0 kbit/s"], ["Video Stream", "VP8, 5 lost"],
  ]);
  // The newer stream is the current one even if the browser lists the old one first or last.
  assert.deepEqual(rows(meter, old(3, 2100), next(3, 400), codec, loss("old", 5), loss("next", 1)), [
    ["Media Sent", "2.5 kB"], ["Video Stream", "AV1, 6 lost"],
  ]);
  assert.deepEqual(rows(meter, next(4, 1400), old(3, 2100), codec, loss("next", 1), loss("old", 5)), [
    ["Media Sent", "3.5 kB, 8.0 kbit/s"], ["Video Stream", "AV1, 6 lost"],
  ]);
  // An inactive stream counts without being shown as a track.
  assert.deepEqual(rows(meter, old(5, 2200, { active: false })), [["Media Sent", "3.6 kB"]]);
});
