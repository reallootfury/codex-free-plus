#!/usr/bin/env python3
"""Compare reproducible benchmark logs; never infer a system-wide speedup."""
import argparse
import re
import sys
from pathlib import Path

METRIC = re.compile(r"([A-Za-z][A-Za-z0-9_]*)_ms=([0-9]+(?:\.[0-9]+)?)|([A-Za-z][A-Za-z0-9_]*): median ([0-9]+(?:\.[0-9]+)?) ms")


def parse(text):
    result = {}
    for match in METRIC.finditer(text):
        name = match[1] or match[3]
        value = float(match[2] or match[4])
        if name in result:
            raise ValueError(f"duplicate benchmark: {name}")
        if value <= 0:
            raise ValueError(f"nonpositive timing: {name}")
        result[name] = value
    return result


def compare(baseline, candidate, relative, absolute):
    missing = sorted(set(baseline) - set(candidate))
    if not baseline or missing:
        raise ValueError(f"no comparable baseline or missing metrics: {missing}")
    rows = []
    for name, old in sorted(baseline.items()):
        new = candidate[name]
        regressed = new - old > max(old * relative / 100.0, absolute)
        rows.append((name, old, new, regressed))
    return rows


def self_test():
    old = parse("grep_serial_ms=8.425 warm_literal_ms=0.674 sqlite_fts_ms=0.402\nactual_src_serial: median 3.127 ms")
    assert len(old) == 4 and old["sqlite_fts"] == 0.402
    assert compare(old, old, 15, 0.1)[0][-1] is False
    slower = dict(old, grep_serial=20.0)
    assert any(row[-1] for row in compare(old, slower, 15, 0.1))
    try:
        compare(old, {}, 15, 0.1)
    except ValueError:
        pass
    else:
        raise AssertionError("missing metrics accepted")
    print("benchmark comparator self-test passed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", nargs="?")
    parser.add_argument("candidate", nargs="?")
    parser.add_argument("--relative-percent", type=float, default=15.0)
    parser.add_argument("--absolute-ms", type=float, default=0.1)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        self_test()
        return 0
    if not args.baseline or not args.candidate:
        parser.error("baseline and candidate logs are required")
    if args.relative_percent < 0 or args.absolute_ms < 0:
        parser.error("tolerances must be nonnegative")
    try:
        rows = compare(
            parse(Path(args.baseline).read_text()),
            parse(Path(args.candidate).read_text()),
            args.relative_percent,
            args.absolute_ms,
        )
    except (ValueError, OSError) as error:
        print(error, file=sys.stderr)
        return 2
    for name, old, new, regressed in rows:
        print(f"{name}: {old:.3f} -> {new:.3f} ms ({(new / old - 1) * 100:+.1f}%) {'REGRESSION' if regressed else 'OK'}")
    return int(any(row[-1] for row in rows))


if __name__ == "__main__":
    sys.exit(main())
