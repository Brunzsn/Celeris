function runOnce(): string {
  const raw: number[] = [];
  let seed = 31337;
  for (let i = 0; i < 4096; i++) {
    seed = (seed * 48271) % 1000003;
    raw.push(seed % 256);
  }
  const data = Uint8Array.from(raw);
  let crc = 65535;
  const repeats = 8;
  for (let rep = 0; rep < repeats; rep++) {
    for (let i = 0; i < data.length; i++) {
      crc = crc ^ (data[i] << 8);
      for (let bit = 0; bit < 8; bit++) {
        if ((crc & 32768) !== 0) {
          crc = ((crc << 1) ^ 4129) & 65535;
        } else {
          crc = (crc << 1) & 65535;
        }
      }
    }
  }
  return String(data.length) + " " + String(repeats) + " " + String(crc);
}

function bench(runOnce: () => string): [string, number] {
  runOnce();
  runOnce();
  runOnce();
  const times: number[] = [];
  const started = performance.now();
  let count = 0;
  let result = "";
  while (true) {
    const t0 = performance.now();
    result = runOnce();
    times.push(performance.now() - t0);
    count += 1;
    if (count >= 30 && performance.now() - started >= 300) {
      break;
    }
    if (count >= 1000 || performance.now() - started >= 3000) {
      break;
    }
  }
  times.sort((x, y) => x - y);
  const mid = Math.floor(times.length / 2);
  const median = times.length % 2 === 1 ? times[mid] : (times[mid - 1] + times[mid]) / 2;
  return [result, median];
}

if (process.argv.includes("--warm")) {
  const [result, warmMs] = bench(runOnce);
  console.log(result);
  console.log("warm_ms", warmMs);
} else {
  console.log(runOnce());
}
