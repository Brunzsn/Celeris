function buildTree(lo: number, hi: number): any {
  if (lo > hi) {
    return null;
  }
  const mid = (lo + hi) >> 1;
  const left = buildTree(lo, mid - 1);
  const right = buildTree(mid + 1, hi);
  const value = (mid * 37 + mid * mid * 5 + 11) % 997;
  return [value, left, right];
}

function subtreeSum(node: any, depth: number): number {
  if (node === null) {
    return 0;
  }
  let total = node[0] * (depth + 1);
  total += subtreeSum(node[1], depth + 1);
  total += subtreeSum(node[2], depth + 1);
  return total;
}

function runOnce(): string {
  let total = 0;
  for (let round = 0; round < 100; round++) {
    const tree = buildTree(0, 1022);
    total = (total + subtreeSum(tree, 0)) % 1000000007;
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
