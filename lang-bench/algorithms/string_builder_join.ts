function runOnce(): string {
  const alphabet = "abcdefghijklmnopqrstuvwxyz0123456789-,:";
  const chunks: string[] = [];
  for (let i = 0; i < 10000; i++) {
    const v = (i * 37 + 11) % 1009;
    chunks.push("row-" + String(i % 500) + "-" + String(v));
  }
  const joined = chunks.join(",");
  let checksum = 0;
  for (let i = 0; i < joined.length; i++) {
    const ch = joined[i];
    const v = alphabet.indexOf(ch);
    checksum = (checksum * 33 + v + 1) % 1000000007;
  }
  return String(joined.length) + " " + String(chunks.length) + " " + String(checksum);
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
