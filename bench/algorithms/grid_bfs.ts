function shortestPath(grid: string[], start: number[], target: number[]): number | null {
  const rows = grid.length;
  const cols = grid[0].length;

  const visited: boolean[][] = Array.from({ length: rows }, () => new Array<boolean>(cols).fill(false));
  const queue: number[][] = [[start[0], start[1], 0]];
  visited[start[0]][start[1]] = true;
  const directions: number[][] = [[1, 0], [-1, 0], [0, 1], [0, -1]];

  while (queue.length > 0) {
    const [row, col, steps] = queue.shift()!;
    if (row === target[0] && col === target[1]) {
      return steps;
    }
    for (const [dr, dc] of directions) {
      const nextRow = row + dr;
      const nextCol = col + dc;
      if (nextRow < 0 || nextRow >= rows || nextCol < 0 || nextCol >= cols) {
        continue;
      }
      if (visited[nextRow][nextCol]) {
        continue;
      }
      if (grid[nextRow][nextCol] === "#") {
        continue;
      }
      visited[nextRow][nextCol] = true;
      queue.push([nextRow, nextCol, steps + 1]);
    }
  }
  return null;
}

function runOnce(): string {
  const size = 36;
  const grid: string[] = [];
  for (let r = 0; r < size; r++) {
    let row = "";
    for (let c = 0; c < size; c++) {
      if ((r * 7 + c * 11) % 17 === 0 && !(r === 0 && c === 0) && !(r === size - 1 && c === size - 1)) {
        row += "#";
      } else {
        row += ".";
      }
    }
    grid.push(row);
  }

  let total = 0;
  for (let attempt = 0; attempt < 60; attempt++) {
    const distance = shortestPath(grid, [0, 0], [size - 1, size - 1]);
    if (distance !== null) {
      total += distance;
    }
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