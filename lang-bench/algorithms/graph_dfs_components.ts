function runOnce(): string {
  const n = 2500;
  const adj: number[][] = [];
  for (let i = 0; i < n; i++) {
    adj.push([]);
  }
  for (let u = 0; u < n; u++) {
    for (let k = 0; k < 3; k++) {
      const v = (u * 17 + k * 37 + 5) % n;
      adj[u].push(v);
      adj[v].push(u);
    }
  }
  const visited: boolean[] = new Array(n).fill(false);
  let components = 0;
  let checksum = 0;
  for (let start = 0; start < n; start++) {
    if (visited[start]) {
      continue;
    }
    components += 1;
    const stack: number[] = [start];
    visited[start] = true;
    while (stack.length > 0) {
      const node = stack.pop()!;
      checksum = (checksum * 131 + node + components * 7) % 1000000007;
      for (const nb of adj[node]) {
        if (!visited[nb]) {
          visited[nb] = true;
          stack.push(nb);
        }
      }
    }
  }
  return String(components) + " " + String(checksum);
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
