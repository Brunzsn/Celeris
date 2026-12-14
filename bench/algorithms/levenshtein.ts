function levenshtein(a: string, b: string): number {
  if (a === b) {
    return 0;
  }
  let prev: number[] = Array.from({ length: b.length + 1 }, (_v, i) => i);
  for (let i = 1; i <= a.length; i++) {
    const cur: number[] = [i];
    for (let j = 1; j <= b.length; j++) {
      const cost = a[i - 1] === b[j - 1] ? 0 : 1;
      const deletion = prev[j] + 1;
      const insertion = cur[j - 1] + 1;
      const substitution = prev[j - 1] + cost;
      cur.push(Math.min(deletion, insertion, substitution));
    }
    prev = cur;
  }
  return prev[b.length];
}

function runOnce(): string {
  const alphabet = "abcdefghijklmnopqrstuvwxyz";
  let a = "";
  let b = "";
  for (let i = 0; i < 28; i++) {
    a += alphabet[i % 26];
  }
  for (let i = 0; i < 24; i++) {
    b += alphabet[(i * 7 + 3) % 26];
  }

  let total = 0;
  for (let attempt = 0; attempt < 100; attempt++) {
    total += levenshtein(a, b);
    a = a.slice(1) + a[0];
    b = b.slice(1) + b[0];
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