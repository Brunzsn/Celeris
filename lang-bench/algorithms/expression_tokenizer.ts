function runOnce(): string {
  const groups = 2500;
  const pieces: string[] = [];
  let seed = 8642;
  for (let i = 0; i < groups; i++) {
    seed = (seed * 48271) % 1000003;
    const a = seed % 97 + 1;
    seed = (seed * 48271) % 1000003;
    const b = seed % 89 + 1;
    seed = (seed * 48271) % 1000003;
    const c = seed % 71 + 1;
    pieces.push(String(a) + " * " + String(b) + " + " + String(c) + " - " + String(a));
  }
  const text = pieces.join(" ");
  const tokens: number[][] = [];
  let i = 0;
  const n = text.length;
  const digits = "0123456789";
  let sumNumbers = 0;
  let numCount = 0;
  let opCount = 0;
  let inNum = false;
  let num = 0;
  while (i < n) {
    const ch = text[i];
    if (ch === " ") {
      if (inNum) {
        tokens.push([0, num]);
        sumNumbers += num;
        numCount += 1;
        num = 0;
        inNum = false;
      }
    } else if (digits.indexOf(ch) >= 0) {
      const d = digits.indexOf(ch);
      num = num * 10 + d;
      inNum = true;
    } else {
      if (inNum) {
        tokens.push([0, num]);
        sumNumbers += num;
        numCount += 1;
        num = 0;
        inNum = false;
      }
      let op = 0;
      if (ch === "+") {
        op = 1;
      } else if (ch === "-") {
        op = 2;
      } else if (ch === "*") {
        op = 3;
      }
      tokens.push([1, op]);
      opCount += 1;
    }
    i += 1;
  }
  if (inNum) {
    tokens.push([0, num]);
    sumNumbers += num;
    numCount += 1;
  }
  let checksum = 0;
  for (const token of tokens) {
    const kind = token[0];
    const value = token[1];
    if (kind === 0) {
      checksum = (checksum * 17 + value) % 1000000007;
    } else {
      checksum = (checksum * 17 + value * 7 + 3) % 1000000007;
    }
  }
  return String(text.length) + " " + String(tokens.length) + " " + String(numCount) + " " + String(opCount) + " " + String(sumNumbers) + " " + String(checksum);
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
