import sys
import time

def run_once():
    n = 1000
    adj = []
    for i in range(n):
        adj.append([])
    for u in range(n):
        for e in range(5):
            v = (u * 7 + e * 131 + 3) % n
            w = 1 + ((u * 17 + e * 29) % 50)
            adj[u].append([v, w])
    INF = 1000000000
    total = 0
    for s_idx in range(6):
        source = (s_idx * 173 + 11) % n
        dist = []
        for i in range(n):
            dist.append(INF)
        dist[source] = 0
        heap = [[0, source]]
        while len(heap) > 0:
            top = heap[0]
            last = heap.pop()
            if len(heap) > 0:
                heap[0] = last
                idx = 0
                while True:
                    left = idx * 2 + 1
                    if left >= len(heap):
                        break
                    right = left + 1
                    smallest = left
                    if right < len(heap) and heap[right][0] < heap[left][0]:
                        smallest = right
                    if heap[idx][0] <= heap[smallest][0]:
                        break
                    tmp = heap[idx]
                    heap[idx] = heap[smallest]
                    heap[smallest] = tmp
                    idx = smallest
            d = top[0]
            u = top[1]
            if d != dist[u]:
                continue
            for edge in adj[u]:
                v = edge[0]
                nd = d + edge[1]
                if nd < dist[v]:
                    dist[v] = nd
                    heap.append([nd, v])
                    idx = len(heap) - 1
                    while idx > 0:
                        parent = (idx - 1) >> 1
                        if heap[parent][0] <= heap[idx][0]:
                            break
                        tmp = heap[parent]
                        heap[parent] = heap[idx]
                        heap[idx] = tmp
                        idx = parent
        reachable = 0
        source_sum = 0
        for i in range(n):
            if dist[i] < INF:
                reachable += 1
                source_sum += dist[i]
        total = (total + reachable * 1000 + source_sum + source) % 1000000007
    return f"{total}"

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
