import sys
import time

def run_once():
    n = 2000
    parent = []
    rank = []
    for i in range(n):
        parent.append(i)
        rank.append(0)
    seed = 909
    checksum = 0
    found_roots = 0
    for step in range(30000):
        seed = (seed * 48271) % 1000003
        a = seed % n
        seed = (seed * 48271) % 1000003
        b = seed % n
        x = a
        while parent[x] != x:
            parent[x] = parent[parent[x]]
            x = parent[x]
        ra = x
        x = b
        while parent[x] != x:
            parent[x] = parent[parent[x]]
            x = parent[x]
        rb = x
        if ra != rb:
            if rank[ra] < rank[rb]:
                parent[ra] = rb
            elif rank[ra] > rank[rb]:
                parent[rb] = ra
            else:
                parent[rb] = ra
                rank[ra] += 1
        else:
            found_roots += 1
        checksum = (checksum + ra + rb * 3 + (step % 7)) % 1000000007
    components = 0
    for i in range(n):
        if parent[i] == i:
            components += 1
    return f"{components} {found_roots} {checksum}"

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
