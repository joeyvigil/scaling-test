#!/usr/bin/env python3
"""Generate oha input files with Zipf-skewed product ids.

Usage: bench/gen_load.py BASE_URL OUT_DIR [--rows 1000000] [--skew 0.99] [--count 200000]

Writes OUT_DIR/reads.txt (one GET URL per line, for --urls-from-file) and
OUT_DIR/orders.txt (one JSON body per line, for -Z). Popular products get most of
the traffic, as in real catalogs; ranks are scattered across the id space so hot
rows don't sit on the same pages.
"""
import argparse, bisect, itertools, json, pathlib, random

ap = argparse.ArgumentParser()
ap.add_argument("base_url")
ap.add_argument("out_dir")
ap.add_argument("--rows", type=int, default=1_000_000)
ap.add_argument("--skew", type=float, default=0.99)
ap.add_argument("--count", type=int, default=200_000)
ap.add_argument("--seed", type=int, default=1)
a = ap.parse_args()

rng = random.Random(a.seed)
cdf = list(itertools.accumulate(1 / (r ** a.skew) for r in range(1, a.rows + 1)))
total = cdf[-1]

def product_id():
    rank = bisect.bisect_left(cdf, rng.random() * total)  # 0-based
    return rank * 7919 % a.rows + 1  # 7919 is coprime with the row count, so this is a permutation

out = pathlib.Path(a.out_dir)
out.mkdir(parents=True, exist_ok=True)
base = a.base_url.rstrip("/")
with open(out / "reads.txt", "w") as f:
    for _ in range(a.count):
        f.write(f"{base}/products/{product_id()}\n")
with open(out / "orders.txt", "w") as f:
    for _ in range(a.count):
        f.write(json.dumps({"product_id": product_id(), "quantity": rng.randint(1, 3)}) + "\n")
print(f"wrote {a.count} reads and orders to {out}")
