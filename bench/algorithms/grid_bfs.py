import sys
import time


def shortest_path(grid, start, target):
    rows = len(grid)
    cols = len(grid[0])

    visited = [[False] * cols for _ in range(rows)]
    queue = [[start[0], start[1], 0]]
    visited[start[0]][start[1]] = True
    directions = [[1, 0], [-1, 0], [0, 1], [0, -1]]

    while queue:
        row, col, steps = queue.pop(0)
        if row == target[0] and col == target[1]:
            return steps
        for dr, dc in directions:
            next_row = row + dr
            next_col = col + dc
            if next_row < 0 or next_row >= rows or next_col < 0 or next_col >= cols:
                continue
            if visited[next_row][next_col]:
                continue
            if grid[next_row][next_col] == "#":
                continue
            visited[next_row][next_col] = True
            queue.append([next_row, next_col, steps + 1])
    return None


def run_once():
    size = 36
    grid = []
    for r in range(size):
        row = ""
        for c in range(size):
            if (r * 7 + c * 11) % 17 == 0 and not (r == 0 and c == 0) and not (r == size - 1 and c == size - 1):
                row += "#"
            else:
                row += "."
        grid.append(row)

    total = 0
    for _ in range(60):
        distance = shortest_path(grid, [0, 0], [size - 1, size - 1])
        if distance is not None:
            total += distance
    return str(total)



def bench(run_once):
    run_once()
    run_once()
    run_once()
    times = []
    started = time.perf_counter() * 1000
    count = 0
    result = ""
    while True:
        t0 = time.perf_counter() * 1000
        result = run_once()
        times.append(time.perf_counter() * 1000 - t0)
        count += 1
        if count >= 30 and time.perf_counter() * 1000 - started >= 300:
            break
        if count >= 1000 or time.perf_counter() * 1000 - started >= 3000:
            break
    times.sort()
    mid = len(times) // 2
    median = times[mid] if len(times) % 2 == 1 else (times[mid - 1] + times[mid]) / 2
    return result, median


if "--warm" in sys.argv:
    result, warm_ms = bench(run_once)
    print(result)
    print("warm_ms", warm_ms)
else:
    print(run_once())