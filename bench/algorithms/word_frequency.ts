function runOnce(): string {
  const base = "The quick brown fox jumps over the lazy dog. ";
  const text = base.repeat(3000);

  const counts = new Map<string, number>();
  for (const word of text.toLowerCase().trim().split(/\s+/)) {
    counts.set(word, (counts.get(word) ?? 0) + 1);
  }

  let score = 0;
  let idx = 0;
  for (const [word, count] of counts.entries()) {
    score += count * (idx + 1) * word.length;
    idx += 1;
  }
  return String(counts.size) + " " + String(score) + " " + String(counts.get("the")) + " " + String(counts.get("quick"));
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