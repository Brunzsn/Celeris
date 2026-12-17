function runOnce(): string {
  const items = 320;
  const capacity = 1200;
  const dp: number[] = [];
  for (let w = 0; w <= capacity; w++) {
    dp.push(0);
  }
  for (let i = 0; i < items; i++) {
    const weight = 1 + ((i * 37 + 13) % 97);
    const value = 1 + ((i * 91 + 7) % 211);
    let w = capacity;
    while (w >= weight) {
      const cand = dp[w - weight] + value;
      if (cand > dp[w]) {
        dp[w] = cand;
      }
      w -= 1;
    }
  }
  let checksum = 0;
  for (let idx = 0; idx < dp.length; idx++) {
    checksum = (checksum + dp[idx] * (idx % 97 + 1)) % 1000000007;
  }
  return String(dp[capacity]) + " " + String(checksum);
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
