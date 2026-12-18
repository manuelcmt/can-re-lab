// Bus helpers on top of a gsusb-web channel (duck-typed, no import of the driver).

/** Passive bit-rate detection: tries each rate in listen-only mode with bus-error reporting and
 * picks the first with clean traffic (frames and no error frames), else the best frames/errors
 * ratio. Leaves the channel stopped. Never transmits (listen-only never ACKs). */
export async function detectBitrate(channel, {
  rates = [500000, 250000, 125000, 1000000, 800000, 100000, 83333, 50000, 33333],
  dwellMs = 400,
  onProgress = () => {},
} = {}) {
  const results = [];
  let counts = { frames: 0, errors: 0 };
  const detector = {
    matches: () => true,
    onDetect: (f) => {
      if (f.isError) counts.errors++;
      else counts.frames++;
    },
  };
  channel.addDetector(detector);
  try {
    for (const rate of rates) {
      if (channel.started) await channel.stop();
      try {
        await channel.setBitrate(rate);
      } catch {
        continue; // the adapter clock can't produce this rate
      }
      counts = { frames: 0, errors: 0 };
      await channel.start({ listenOnly: true, berrReporting: true });
      await new Promise((r) => setTimeout(r, dwellMs));
      await channel.stop();
      results.push({ bitrate: rate, ...counts });
      onProgress(results.at(-1));
      if (counts.frames >= 3 && counts.errors === 0) return { bitrate: rate, results };
    }
  } finally {
    channel.removeDetector(detector);
  }
  const best = results.filter((r) => r.frames > 0).sort((a, b) => b.frames / (b.errors + 1) - a.frames / (a.errors + 1))[0];
  return { bitrate: best?.bitrate ?? null, results };
}
