import sys
import time

def run_once():
    heap = []
    seed = 555
    inserted = 0
    popped = 0
    checksum = 0
    for step in range(30000):
        seed = (seed * 48271) % 1000003
        op = seed % 3
        if op != 0 or len(heap) == 0:
            seed = (seed * 48271) % 1000003
            value = seed % 100000
            heap.append(value)
            idx = len(heap) - 1
            while idx > 0:
                parent = (idx - 1) >> 1
                if heap[parent] <= heap[idx]:
                    break
                tmp = heap[parent]
                heap[parent] = heap[idx]
                heap[idx] = tmp
                idx = parent
            inserted += 1
        else:
            root = heap[0]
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
                    if right < len(heap) and heap[right] < heap[left]:
                        smallest = right
                    if heap[idx] <= heap[smallest]:
                        break
                    tmp = heap[idx]
                    heap[idx] = heap[smallest]
                    heap[smallest] = tmp
                    idx = smallest
            popped += 1
            checksum = (checksum + root * (popped % 97 + 1)) % 1000000007
    root = heap[0] if len(heap) > 0 else 0
    return f"{inserted} {popped} {len(heap)} {root} {checksum}"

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
