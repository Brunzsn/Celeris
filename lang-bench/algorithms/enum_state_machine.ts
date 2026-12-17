function step(state: number[], event: number): number[] {
  const kind = state[0];
  if (kind === 0) {
    if (event === 0) {
      return [1, 1];
    }
    return [0, 0];
  }
  if (kind === 1) {
    const count = state[1];
    if (event === 1) {
      return [2, count * 3];
    }
    if (event === 3) {
      return [0, 0];
    }
    return [1, count + 1];
  }
  if (kind === 2) {
    const total = state[1];
    if (event === 2) {
      return [3, total % 11];
    }
    return [2, total + event + 2];
  }
  const left = state[1];
  if (left === 0) {
    return [0, 0];
  }
  return [3, left - 1];
}

function stateScore(state: number[]): number {
  const kind = state[0];
  const value = state[1];
  if (kind === 0) {
    return 1;
  }
  if (kind === 1) {
    return value + 2;
  }
  if (kind === 2) {
    return value % 97 + 3;
  }
  return value + 4;
}

function runOnce(): string {
  let state = [0, 0];
  let seed = 1357;
  let checksum = 0;
  for (let stepIdx = 0; stepIdx < 40000; stepIdx++) {
    seed = (seed * 48271) % 1000003;
    const event = seed % 4;
    state = step(state, event);
    if (stepIdx % 7 === 0) {
      checksum = (checksum * 31 + stateScore(state)) % 1000000007;
    }
  }
  return String(stateScore(state)) + " " + String(checksum);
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
