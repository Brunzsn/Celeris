function runOnce(): string {
  const alphabet = "abcdef";
  const groups = 12000;
  let seed = 4711;
  const parts: string[] = [];
  for (let i = 0; i < groups; i++) {
    seed = (seed * 48271) % 1000003;
    const ch = alphabet[seed % 6];
    seed = (seed * 48271) % 1000003;
    const run = 1 + (seed % 9);
    parts.push(ch.repeat(run));
  }
  const text = parts.join("");
  let i = 0;
  let runs = 0;
  let checksum = 0;
  const encodedParts: string[] = [];
  const n = text.length;
  while (i < n) {
    const ch = text[i];
    const start = i;
    i += 1;
    while (i < n && text[i] === ch) {
      i += 1;
    }
    const count = i - start;
    encodedParts.push(ch);
    encodedParts.push(String(count));
    runs += 1;
    checksum = (checksum * 31 + count * (runs % 13 + 1) + count * count) % 1000000007;
  }
  const encoded = encodedParts.join("");
  return String(text.length) + " " + String(runs) + " " + String(encoded.length) + " " + String(checksum) + " " + encoded.slice(0, 12);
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
