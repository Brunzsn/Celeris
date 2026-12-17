function runOnce(): string {
  const n = 5000;
  const adj: number[][] = [];
  const indeg: number[] = [];
  for (let i = 0; i < n; i++) {
    adj.push([]);
    indeg.push(0);
  }
  for (let u = 0; u < n; u++) {
    for (let k = 0; k < 4; k++) {
      const v = u + 1 + ((u * 7 + k * 13) % 23);
      if (v < n) {
        adj[u].push(v);
        indeg[v] += 1;
      }
    }
  }
  const queue: number[] = [];
  for (let i = 0; i < n; i++) {
    if (indeg[i] === 0) {
      queue.push(i);
    }
  }
  let head = 0;
  let processed = 0;
  let checksum = 0;
  while (head < queue.length) {
    const u = queue[head];
    head += 1;
    processed += 1;
    checksum = (checksum * 131 + u * (head % 97 + 1)) % 1000000007;
    for (const v of adj[u]) {
      indeg[v] -= 1;
      if (indeg[v] === 0) {
        queue.push(v);
      }
    }
  }
  return String(processed) + " " + String(checksum) + " " + String(queue.length);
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
