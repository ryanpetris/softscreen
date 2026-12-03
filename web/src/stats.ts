type Stream = { time: number; bytes: number; lost: number };
type Track = { codec?: string; lost?: number; jitter?: number };

// Times are in seconds. A measurement the browser does not report is undefined.
export type CastStats = {
  // RTP payload over every connection of the cast, without packet headers.
  bytes: number;
  bitrate?: number;
  video?: Track;
  audio?: Track;
  encoded?: { width?: number; height?: number; framesPerSecond?: number };
  roundTrip?: number;
};

const kinds = ["video", "audio"] as const;

function codecName(mime?: string) {
  const name = mime?.split("/")[1];
  return name?.toLowerCase() === "opus" ? "Opus" : name;
}

// Adds up the reports of one cast, which can take several connections.
export class Meter {
  stats?: CastStats;
  private bytes = 0;
  private lost = { video: 0, audio: 0 };
  // The newest counters of each connection's streams by SSRC, in the order the streams appeared.
  private seen = new WeakMap<object, Map<number, Stream>>();
  // The streams' counters from the previous live report, if it was complete.
  private previous = new Map<number, Stream>();

  // A report that is not live only adds what the totals miss.
  record(connection: object, report: RTCStatsReport, live: boolean, audioExpected: boolean) {
    const entries = [...report.values()];
    const streams = this.seen.get(connection) ?? new Map<number, Stream>();
    this.seen.set(connection, streams);
    const reported = new Map<number, { outbound: RTCOutboundRtpStreamStats; remote: any }>();
    for (const outbound of entries) {
      if (outbound.type !== "outbound-rtp" || outbound.bytesSent === undefined) continue;
      const { ssrc, timestamp: time, bytesSent: bytes } = outbound;
      const kind: typeof kinds[number] = outbound.kind;
      const before = streams.get(ssrc);
      // Reports can arrive out of order.
      if (before && time < before.time) continue;
      const remote = entries.find(entry => entry.type === "remote-inbound-rtp" &&
        (entry.localId === outbound.id || entry.id === outbound.remoteId));
      // Duplicate packets can make the reported loss negative.
      const lost = Math.max(0, remote?.packetsLost ?? before?.lost ?? 0);
      this.bytes += bytes - (before?.bytes ?? 0);
      this.lost[kind] += lost - (before?.lost ?? 0);
      streams.set(ssrc, { time, bytes, lost });
      reported.set(ssrc, { outbound, remote });
    }
    if (!live) {
      if (this.bytes) this.stats = { ...this.stats, bytes: this.bytes };
      return;
    }
    if (!this.stats && !streams.size) return;

    const stats: CastStats = this.stats = { bytes: this.bytes };
    const previous = this.previous;
    this.previous = new Map();
    const rates: (number | undefined)[] = [];
    for (const kind of kinds) {
      if (kind === "audio" && !audioExpected) continue;
      // The sender adds at most one track of each kind, with a single encoding. A browser can
      // still list the stream that a newer one replaced.
      const current = [...streams.keys()].reverse().map(ssrc => reported.get(ssrc))
        .find(stream => stream?.outbound.kind === kind && stream.outbound.active !== false);
      if (!current) continue;
      const { outbound, remote } = current;
      const now = streams.get(outbound.ssrc)!;
      const before = previous.get(outbound.ssrc);
      this.previous.set(outbound.ssrc, now);
      rates.push(before && now.time > before.time
        ? (now.bytes - before.bytes) * 8000 / (now.time - before.time) : undefined);
      stats[kind] = {
        codec: codecName(outbound.codecId && report.get(outbound.codecId)?.mimeType),
        lost: remote?.packetsLost === undefined ? undefined : this.lost[kind],
        jitter: remote?.jitter,
      };
      // Zero means no receiver report has measured it.
      stats.roundTrip ??= remote?.roundTripTime || undefined;
      if (kind === "video") {
        stats.encoded = {
          width: outbound.frameWidth, height: outbound.frameHeight, framesPerSecond: outbound.framesPerSecond,
        };
      }
    }
    // The total rate needs two consecutive readings for every active track.
    if (stats.video && (!audioExpected || stats.audio)) {
      stats.bitrate = rates.reduce((sum, rate) =>
        sum === undefined || rate === undefined ? undefined : sum + rate, 0);
    } else {
      this.previous.clear();
    }
  }

  // Keeps the total and drops the measurements of a connection that does not carry media now.
  pause() {
    this.previous.clear();
    this.stats &&= { bytes: this.bytes };
  }
}

function scaled(value: number, units: string[]) {
  let unit = 0;
  // 999.95 rounds to 1000.0.
  while (value >= 999.95 && unit + 1 < units.length) {
    value /= 1000;
    unit++;
  }
  return `${value.toFixed(unit && 1)} ${units[unit]}`;
}

const ms = (seconds: number) => `${(seconds * 1000).toFixed(1)} ms`;

function trackText({ codec, lost, jitter }: Track) {
  return [
    codec,
    lost !== undefined && `${lost} lost`,
    jitter !== undefined && `${ms(jitter)} jitter`,
  ];
}

// Label and value rows, without those that have nothing to show.
export function statsRows({ bytes, bitrate, video, audio, encoded, roundTrip }: CastStats) {
  const { width, height, framesPerSecond } = encoded ?? {};
  const rows: [string, (string | false | undefined)[]][] = [
    ["Media Sent", [
      scaled(bytes, ["B", "kB", "MB", "GB"]),
      bitrate !== undefined && scaled(bitrate, ["bit/s", "kbit/s", "Mbit/s", "Gbit/s"]),
    ]],
    ["Encoded Video", [
      !!width && !!height && `${width}x${height}`,
      framesPerSecond !== undefined && `${Math.round(framesPerSecond)} fps`,
    ]],
    ["Video Stream", video ? trackText(video) : []],
    ["Audio Stream", audio ? trackText(audio) : []],
    ["Network RTT", [roundTrip !== undefined && ms(roundTrip)]],
  ];
  return rows.map(([label, parts]) => [label, parts.filter(Boolean).join(", ")]).filter(([, value]) => value);
}
