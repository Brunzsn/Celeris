function runOnce(): string {
  const groups = 5000;
  const program: number[][] = [];
  let seed = 9876;
  for (let i = 0; i < groups; i++) {
    seed = (seed * 48271) % 1000003;
    program.push([0, seed % 101]);
    seed = (seed * 48271) % 1000003;
    program.push([0, seed % 97]);
    program.push([1, 0]);
    seed = (seed * 48271) % 1000003;
    program.push([0, seed % 89]);
    program.push([2, 0]);
    seed = (seed * 48271) % 1000003;
    program.push([3, seed % 31]);
  }
  const stack: number[] = [];
  let acc = 0;
  let executed = 0;
  const MOD = 1000003;
  for (const inst of program) {
    const op = inst[0];
    const arg = inst[1];
    executed += 1;
    if (op === 0) {
      stack.push(arg);
    } else if (op === 1) {
      const b = stack.pop()!;
      const a = stack.pop()!;
      stack.push((a + b) % MOD);
    } else if (op === 2) {
      const b = stack.pop()!;
      const a = stack.pop()!;
      stack.push((a * b) % MOD);
    } else {
      const v = stack.pop()!;
      stack.push((v * 3 + arg) % MOD);
    }
  }
  while (stack.length > 0) {
    acc = (acc * 17 + stack.pop()!) % 1000000007;
  }
  return String(executed) + " " + String(program.length) + " " + String(acc);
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
