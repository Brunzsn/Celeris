function makeAdder(k: number): (x: number) => number {
  return (x: number) => x + k;
}

function makeMultiplier(k: number): (x: number) => number {
  return (x: number) => x * k;
}

function mapValues(values: number[], f: (x: number) => number): number[] {
  const out: number[] = [];
  for (const v of values) {
    out.push(f(v));
  }
  return out;
}

function filterValues(values: number[], pred: (x: number) => boolean): number[] {
  const out: number[] = [];
  for (const v of values) {
    if (pred(v)) {
      out.push(v);
    }
  }
  return out;
}

function foldValues(values: number[], f: (acc: number, x: number) => number, init: number): number {
  let acc = init;
  for (const v of values) {
    acc = f(acc, v);
  }
  return acc;
}

function runOnce(): string {
  const n = 12000;
  const values: number[] = [];
  let seed = 2468;
  for (let i = 0; i < n; i++) {
    seed = (seed * 48271) % 1000003;
    values.push(seed % 10000);
  }
  const add7 = makeAdder(7);
  const mul3 = makeMultiplier(3);
  const mapped = mapValues(values, (x: number) => add7(x));
  const filtered = filterValues(mapped, (x: number) => x % 5 !== 0);
  const doubled = mapValues(filtered, (x: number) => mul3(x));
  const total = foldValues(doubled, (acc: number, x: number) => (acc + x) % 1000000007, 0);
  const checksum = foldValues(doubled, (acc: number, x: number) => (acc * 31 + x) % 1000000007, 0);
  return String(values.length) + " " + String(doubled.length) + " " + String(total) + " " + String(checksum);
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
