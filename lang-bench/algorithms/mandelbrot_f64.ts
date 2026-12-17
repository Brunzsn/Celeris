function runOnce(): string {
  const width = 100;
  const height = 75;
  const maxIter = 100;
  let count = 0;
  let checksum = 0;
  for (let py = 0; py < height; py++) {
    const cy = -1.2 + 2.4 * py / (height - 1);
    for (let px = 0; px < width; px++) {
      const cx = -2.0 + 3.0 * px / (width - 1);
      let x = 0.0;
      let y = 0.0;
      let steps = 0;
      let escaped = false;
      while (steps < maxIter) {
        const x2 = x * x;
        const y2 = y * y;
        if (x2 + y2 > 4.0) {
          escaped = true;
          break;
        }
        y = 2.0 * x * y + cy;
        x = x2 - y2 + cx;
        steps += 1;
      }
      if (escaped) {
        count += 1;
        checksum += steps * ((px + py * 3) % 17 + 1);
      } else {
        checksum += maxIter;
      }
    }
  }
  return String(count) + " " + String(checksum);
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
