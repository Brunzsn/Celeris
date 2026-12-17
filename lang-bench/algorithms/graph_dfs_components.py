import sys
import time

def run_once():
    n = 2500
    adj = []
    for i in range(n):
        adj.append([])
    for u in range(n):
        for k in range(3):
            v = (u * 17 + k * 37 + 5) % n
            adj[u].append(v)
            adj[v].append(u)
    visited = [False] * n
    components = 0
    checksum = 0
    for start in range(n):
        if visited[start]:
            continue
        components += 1
        stack = [start]
        visited[start] = True
        while len(stack) > 0:
            node = stack.pop()
            checksum = (checksum * 131 + node + components * 7) % 1000000007
            for nb in adj[node]:
                if not visited[nb]:
                    visited[nb] = True
                    stack.append(nb)
    return f"{components} {checksum}"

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
