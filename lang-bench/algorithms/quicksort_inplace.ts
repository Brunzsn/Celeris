function runOnce(): string {
  const n = 6000;
  const values: number[] = [];
  let seed = 12345;
  for (let i = 0; i < n; i++) {
    seed = (seed * 48271) % 1000003;
    values.push(seed % 100000);
  }
  const stack: number[][] = [[0, n - 1]];
  while (stack.length > 0) {
    const top = stack.pop()!;
    const lo = top[0];
    const hi = top[1];
    if (lo >= hi) {
      continue;
    }
    const mid = (lo + hi) >> 1;
    const pivot = values[mid];
    let i = lo;
    let j = hi;
    while (i <= j) {
      while (values[i] < pivot) {
        i += 1;
      }
      while (values[j] > pivot) {
        j -= 1;
      }
      if (i <= j) {
        const tmp = values[i];
        values[i] = values[j];
        values[j] = tmp;
        i += 1;
        j -= 1;
      }
    }
    if (lo < j) {
      stack.push([lo, j]);
    }
    if (i < hi) {
      stack.push([i, hi]);
    }
  }
  let checksum = 0;
  for (let idx = 0; idx < values.length; idx++) {
    checksum = (checksum + values[idx] * (idx + 1)) % 1000000007;
  }
  return String(values.length) + " " + String(values[0]) + " " + String(values[n - 1]) + " " + String(checksum);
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
