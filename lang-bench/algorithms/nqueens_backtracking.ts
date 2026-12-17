function countSolutions(cols: number, diag1: number, diag2: number, full: number): number {
  if (cols === full) {
    return 1;
  }
  let total = 0;
  let avail = full & ~(cols | diag1 | diag2);
  while (avail !== 0) {
    const bit = avail & -avail;
    avail -= bit;
    total += countSolutions(cols | bit, ((diag1 | bit) << 1) & full, (diag2 | bit) >> 1, full);
  }
  return total;
}

function runOnce(): string {
  let total = 0;
  for (let n = 8; n < 12; n++) {
    const full = (1 << n) - 1;
    total += countSolutions(0, 0, 0, full);
  }
  return String(total);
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
