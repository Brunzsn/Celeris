function runOnce(): string {
  const capacity = 64;
  const cache = new Map<number, number>();
  const order: number[] = [];
  let score = 0;
  let hits = 0;
  let misses = 0;
  let seed = 2024;
  for (let step = 0; step < 30000; step++) {
    seed = (seed * 48271) % 1000003;
    const key = seed % 256;
    if (cache.has(key)) {
      const val = cache.get(key)! + 1;
      cache.set(key, val);
      let idx = 0;
      while (order[idx] !== key) {
        idx += 1;
      }
      while (idx + 1 < order.length) {
        order[idx] = order[idx + 1];
        idx += 1;
      }
      order[order.length - 1] = key;
      hits += 1;
      score = (score + val * 3 + key) % 1000000007;
    } else {
      if (order.length === capacity) {
        const old = order[0];
        for (let j = 1; j < capacity; j++) {
          order[j - 1] = order[j];
        }
        order[capacity - 1] = key;
        cache.delete(old);
      } else {
        order.push(key);
      }
      cache.set(key, step + 1);
      misses += 1;
      score = (score + key + 1) % 1000000007;
    }
  }
  return String(cache.size) + " " + String(hits) + " " + String(misses) + " " + String(score) + " " + String(order[0]) + " " + String(order[order.length - 1]);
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
