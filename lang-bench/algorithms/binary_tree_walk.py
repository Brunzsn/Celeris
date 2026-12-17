import sys
import time

def build_tree(lo, hi):
    if lo > hi:
        return None
    mid = (lo + hi) >> 1
    left = build_tree(lo, mid - 1)
    right = build_tree(mid + 1, hi)
    value = (mid * 37 + mid * mid * 5 + 11) % 997
    return [value, left, right]


def subtree_sum(node, depth):
    if node is None:
        return 0
    total = node[0] * (depth + 1)
    total += subtree_sum(node[1], depth + 1)
    total += subtree_sum(node[2], depth + 1)
    return total


def run_once():
    total = 0
    for round in range(100):
        tree = build_tree(0, 1022)
        total = (total + subtree_sum(tree, 0)) % 1000000007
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
