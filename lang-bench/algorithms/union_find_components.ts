function runOnce(): string {
  const n = 2000;
  const parent: number[] = [];
  const rank: number[] = [];
  for (let i = 0; i < n; i++) {
    parent.push(i);
    rank.push(0);
  }
  let seed = 909;
  let checksum = 0;
  let foundRoots = 0;
  for (let step = 0; step < 30000; step++) {
    seed = (seed * 48271) % 1000003;
    const a = seed % n;
    seed = (seed * 48271) % 1000003;
    const b = seed % n;
    let x = a;
    while (parent[x] !== x) {
      parent[x] = parent[parent[x]];
      x = parent[x];
    }
    const ra = x;
    x = b;
    while (parent[x] !== x) {
      parent[x] = parent[parent[x]];
      x = parent[x];
    }
    const rb = x;
    if (ra !== rb) {
      if (rank[ra] < rank[rb]) {
        parent[ra] = rb;
      } else if (rank[ra] > rank[rb]) {
        parent[rb] = ra;
      } else {
        parent[rb] = ra;
        rank[ra] += 1;
      }
    } else {
      foundRoots += 1;
    }
    checksum = (checksum + ra + rb * 3 + (step % 7)) % 1000000007;
  }
  let components = 0;
  for (let i = 0; i < n; i++) {
    if (parent[i] === i) {
      components += 1;
    }
  }
  return String(components) + " " + String(foundRoots) + " " + String(checksum);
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
