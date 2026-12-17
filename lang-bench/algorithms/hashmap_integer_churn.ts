function runOnce(): string {
  const m = new Map<number, number>();
  let seed = 777;
  let checksum = 0;
  for (let step = 0; step < 40000; step++) {
    seed = (seed * 48271) % 1000003;
    const key = seed % 1200;
    const action = seed % 5;
    if (action < 3) {
      const old = m.get(key) ?? 0;
      m.set(key, (old + seed) % 1000003);
      checksum = (checksum + old + 1) % 1000000007;
    } else if (action === 3) {
      if (m.has(key)) {
        const v = m.get(key)!;
        m.delete(key);
        checksum = (checksum + v) % 1000000007;
      }
    } else {
      if (m.has(key)) {
        checksum = (checksum + m.get(key)!) % 1000000007;
      }
    }
  }
  let sumKeys = 0;
  let sumVals = 0;
  for (const [k, v] of m.entries()) {
    sumKeys = (sumKeys + k) % 1000000007;
    sumVals = (sumVals + v) % 1000000007;
  }
  return String(m.size) + " " + String(sumKeys) + " " + String(sumVals) + " " + String(checksum);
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
