function runOnce(): string {
  const size = 56;

  const a: number[][] = [];
  const b: number[][] = [];
  for (let i = 0; i < size; i++) {
    const rowA: number[] = [];
    const rowB: number[] = [];
    for (let j = 0; j < size; j++) {
      rowA.push(((i * 7 + j * 3) % 11) - 5);
      rowB.push(((i * 5 + j * 11) % 13) - 6);
    }
    a.push(rowA);
    b.push(rowB);
  }

  const c: number[][] = Array.from({ length: size }, () => new Array<number>(size).fill(0));

  for (let i = 0; i < size; i++) {
    for (let k = 0; k < size; k++) {
      const aik = a[i][k];
      if (aik !== 0) {
        for (let j = 0; j < size; j++) {
          c[i][j] += aik * b[k][j];
        }
      }
    }
  }

  let checksum = 0;
  for (const row of c) {
    for (const value of row) {
      checksum += value;
    }
  }
  return String(checksum) + " " + String(c[size - 1][size - 1]);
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
