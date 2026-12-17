function runOnce(): string {
  const w = 40;
  const h = 40;
  const passes = 12;
  let grid: number[][] = [];
  for (let r = 0; r < h + 2; r++) {
    const row: number[] = [];
    for (let c = 0; c < w + 2; c++) {
      row.push(0);
    }
    grid.push(row);
  }
  for (let r = 1; r <= h; r++) {
    for (let c = 1; c <= w; c++) {
      grid[r][c] = (r * 29 + c * 47 + r * c * 3) % 256;
    }
  }
  for (let passIdx = 0; passIdx < passes; passIdx++) {
    const out: number[][] = [];
    for (let r = 0; r < h + 2; r++) {
      const row: number[] = [];
      for (let c = 0; c < w + 2; c++) {
        row.push(0);
      }
      out.push(row);
    }
    for (let r = 1; r <= h; r++) {
      for (let c = 1; c <= w; c++) {
        let total = grid[r - 1][c - 1] + grid[r - 1][c] + grid[r - 1][c + 1];
        total += grid[r][c - 1] + grid[r][c] + grid[r][c + 1];
        total += grid[r + 1][c - 1] + grid[r + 1][c] + grid[r + 1][c + 1];
        out[r][c] = total >> 4;
      }
    }
    grid = out;
  }
  let checksum = 0;
  for (let r = 1; r <= h; r++) {
    for (let c = 1; c <= w; c++) {
      checksum = (checksum + grid[r][c] * ((r + c * 3) % 97 + 1)) % 1000000007;
    }
  }
  return String(checksum) + " " + String(grid[1][1]) + " " + String(grid[h][w]);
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
