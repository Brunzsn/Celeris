import json
import math
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any


DEFAULT_CONFIG = '{"name": "levitas", "workers": 4, "retries": 3}'
CONFIG_PATH = Path("/etc/levitas/config.json")


@dataclass(frozen=True)
class Config:
    name: str
    workers: int
    retries: int


def parse_config(text: str) -> Config:
    data: dict[str, Any] = json.loads(text)
    name = str(data.get("name", "app")).strip() or "app"
    return Config(
        name=name,
        workers=max(1, int(data.get("workers", 1))),
        retries=max(0, int(data.get("retries", 0))),
    )


def checksum(values: list[int]) -> int:
    total = 0
    for index, value in enumerate(values):
        total += value * (index + 1)
    return total


def main() -> int:
    config = parse_config(DEFAULT_CONFIG)
    words = config.name.split()
    weights = [math.floor(n / 2) for n in (4, 9, 16)]
    score = checksum(weights) + len(words)
    print(f"{config.name} {config.workers} {config.retries} {score} {CONFIG_PATH.name}", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
