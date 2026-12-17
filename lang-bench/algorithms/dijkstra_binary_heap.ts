function runOnce(): string {
  const n = 1000;
  const adj: number[][][] = [];
  for (let i = 0; i < n; i++) {
    adj.push([]);
  }
  for (let u = 0; u < n; u++) {
    for (let e = 0; e < 5; e++) {
      const v = (u * 7 + e * 131 + 3) % n;
      const w = 1 + ((u * 17 + e * 29) % 50);
      adj[u].push([v, w]);
    }
  }
  const INF = 1000000000;
  let total = 0;
  for (let sIdx = 0; sIdx < 6; sIdx++) {
    const source = (sIdx * 173 + 11) % n;
    const dist: number[] = [];
    for (let i = 0; i < n; i++) {
      dist.push(INF);
    }
    dist[source] = 0;
    const heap: number[][] = [[0, source]];
    while (heap.length > 0) {
      const top = heap[0];
      const last = heap.pop()!;
      if (heap.length > 0) {
        heap[0] = last;
        let idx = 0;
        while (true) {
          const left = idx * 2 + 1;
          if (left >= heap.length) {
            break;
          }
          const right = left + 1;
          let smallest = left;
          if (right < heap.length && heap[right][0] < heap[left][0]) {
            smallest = right;
          }
          if (heap[idx][0] <= heap[smallest][0]) {
            break;
          }
          const tmp = heap[idx];
          heap[idx] = heap[smallest];
          heap[smallest] = tmp;
          idx = smallest;
        }
      }
      const d = top[0];
      const u = top[1];
      if (d !== dist[u]) {
        continue;
      }
      for (const edge of adj[u]) {
        const v = edge[0];
        const nd = d + edge[1];
        if (nd < dist[v]) {
          dist[v] = nd;
          heap.push([nd, v]);
          let idx = heap.length - 1;
          while (idx > 0) {
            const parent = (idx - 1) >> 1;
            if (heap[parent][0] <= heap[idx][0]) {
              break;
            }
            const tmp = heap[parent];
            heap[parent] = heap[idx];
            heap[idx] = tmp;
            idx = parent;
          }
        }
      }
    }
    let reachable = 0;
    let sourceSum = 0;
    for (let i = 0; i < n; i++) {
      if (dist[i] < INF) {
        reachable += 1;
        sourceSum += dist[i];
      }
    }
    total = (total + reachable * 1000 + sourceSum + source) % 1000000007;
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
