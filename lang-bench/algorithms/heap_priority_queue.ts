function runOnce(): string {
  const heap: number[] = [];
  let seed = 555;
  let inserted = 0;
  let popped = 0;
  let checksum = 0;
  for (let step = 0; step < 30000; step++) {
    seed = (seed * 48271) % 1000003;
    const op = seed % 3;
    if (op !== 0 || heap.length === 0) {
      seed = (seed * 48271) % 1000003;
      const value = seed % 100000;
      heap.push(value);
      let idx = heap.length - 1;
      while (idx > 0) {
        const parent = (idx - 1) >> 1;
        if (heap[parent] <= heap[idx]) {
          break;
        }
        const tmp = heap[parent];
        heap[parent] = heap[idx];
        heap[idx] = tmp;
        idx = parent;
      }
      inserted += 1;
    } else {
      const root = heap[0];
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
          if (right < heap.length && heap[right] < heap[left]) {
            smallest = right;
          }
          if (heap[idx] <= heap[smallest]) {
            break;
          }
          const tmp = heap[idx];
          heap[idx] = heap[smallest];
          heap[smallest] = tmp;
          idx = smallest;
        }
      }
      popped += 1;
      checksum = (checksum + root * (popped % 97 + 1)) % 1000000007;
    }
  }
  const root = heap.length > 0 ? heap[0] : 0;
  return String(inserted) + " " + String(popped) + " " + String(heap.length) + " " + String(root) + " " + String(checksum);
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
