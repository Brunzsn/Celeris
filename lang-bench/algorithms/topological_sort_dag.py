import sys
import time

def run_once():
    n = 5000
    adj = []
    indeg = []
    for i in range(n):
        adj.append([])
        indeg.append(0)
    for u in range(n):
        for k in range(4):
            v = u + 1 + ((u * 7 + k * 13) % 23)
            if v < n:
                adj[u].append(v)
                indeg[v] += 1
    queue = []
    for i in range(n):
        if indeg[i] == 0:
            queue.append(i)
    head = 0
    processed = 0
    checksum = 0
    while head < len(queue):
        u = queue[head]
        head += 1
        processed += 1
        checksum = (checksum * 131 + u * (head % 97 + 1)) % 1000000007
        for v in adj[u]:
            indeg[v] -= 1
            if indeg[v] == 0:
                queue.append(v)
    return f"{processed} {checksum} {len(queue)}"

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
