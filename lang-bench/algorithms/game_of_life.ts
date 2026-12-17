function runOnce(): string {
  const size = 42;
  let grid: boolean[][] = [];
  for (let r = 0; r < size; r++) {
    const row: boolean[] = [];
    for (let c = 0; c < size; c++) {
      row.push(false);
    }
    grid.push(row);
  }
  for (let r = 1; r < size - 1; r++) {
    for (let c = 1; c < size - 1; c++) {
      grid[r][c] = (r * 17 + c * 31) % 7 === 0;
    }
  }
  const generations = 40;
  let totalLive = 0;
  let live = 0;
  for (let gen = 0; gen < generations; gen++) {
    const nextGrid: boolean[][] = [];
    for (let r = 0; r < size; r++) {
      const row: boolean[] = [];
      for (let c = 0; c < size; c++) {
        row.push(false);
      }
      nextGrid.push(row);
    }
    live = 0;
    for (let r = 1; r < size - 1; r++) {
      for (let c = 1; c < size - 1; c++) {
        let neighbors = 0;
        if (grid[r - 1][c - 1]) {
          neighbors += 1;
        }
        if (grid[r - 1][c]) {
          neighbors += 1;
        }
        if (grid[r - 1][c + 1]) {
          neighbors += 1;
        }
        if (grid[r][c - 1]) {
          neighbors += 1;
        }
        if (grid[r][c + 1]) {
          neighbors += 1;
        }
        if (grid[r + 1][c - 1]) {
          neighbors += 1;
        }
        if (grid[r + 1][c]) {
          neighbors += 1;
        }
        if (grid[r + 1][c + 1]) {
          neighbors += 1;
        }
        const alive = grid[r][c];
        if (alive && (neighbors === 2 || neighbors === 3)) {
          nextGrid[r][c] = true;
          live += 1;
        } else if (!alive && neighbors === 3) {
          nextGrid[r][c] = true;
          live += 1;
        }
      }
    }
    totalLive += live;
    grid = nextGrid;
  }
  return String(totalLive) + " " + String(live) + " " + String(size);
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
