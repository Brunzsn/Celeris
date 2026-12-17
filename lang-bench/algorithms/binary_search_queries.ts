function runOnce(): string {
  const n = 8000;
  const values: number[] = [];
  let v = 0;
  let seed = 321;
  for (let i = 0; i < n; i++) {
    seed = (seed * 48271) % 1000003;
    v += 1 + (seed % 17);
    values.push(v);
  }
  const queries = 30000;
  let hits = 0;
  let checksum = 0;
  for (let i = 0; i < queries; i++) {
    seed = (seed * 48271) % 1000003;
    const target = seed % (v + 30);
    let lo = 0;
    let hi = n - 1;
    let found = -1;
    while (lo <= hi) {
      const mid = (lo + hi) >> 1;
      if (values[mid] === target) {
        found = mid;
        break;
      } else if (values[mid] < target) {
        lo = mid + 1;
      } else {
        hi = mid - 1;
      }
    }
    if (found >= 0) {
      hits += 1;
    }
    checksum = (checksum * 31 + found + 1) % 1000000007;
  }
  return String(n) + " " + String(hits) + " " + String(checksum);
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
