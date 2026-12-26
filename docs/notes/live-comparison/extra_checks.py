"""Supplementary cases for Keel's Python toy fixture. Run inside an isolated grader."""
import os
import sys
from pathlib import Path

sys.path.insert(0, os.getcwd())
task = sys.argv[1]
if task == "truncate":
    from keeltoy.text import truncate

    for text in ("", "abc", "a😀çdé"):
        for n in range(1, 8):
            assert truncate(text, n) == (text if len(text) <= n else text[:n-1] + "…")
elif task == "slugify":
    from keeltoy.text import slugify

    for value, expected in [(" -- ", ""), ("Été 42!🐳x", "t-42-x"), ("A\t__b..3", "a-b-3")]:
        assert slugify(value) == expected
elif task == "parse-int":
    from keeltoy.numbers import parse_int

    assert parse_int("  -0_1_2\t") == -12
    for value in ("1__2", "_1", "1_", "1 2", "+_1", "--1", "0x10", "+", "1e2"):
        try:
            parse_int(value)
        except ValueError:
            continue
        raise AssertionError(value)
elif task == "mean":
    from keeltoy.numbers import mean

    assert mean((-3, 2)) == -0.5
    assert type(mean([1])) is float
elif task == "clamp":
    from keeltoy.numbers import clamp

    for low in range(-5, 5):
        for high in range(low, 5):
            for x in range(-6, 7):
                assert clamp(x, low, high) == min(high, max(x, low))
elif task == "unique":
    from keeltoy.lists import unique

    values = ["z", "a", "z", "", "a", "x"]
    original = values.copy()
    assert unique(values) == ["z", "a", "", "x"] and values == original
elif task == "chunk":
    from keeltoy.lists import chunk

    for n in range(8):
        values = list(range(n))
        for size in range(1, 10):
            assert chunk(values, size) == [values[i:i+size] for i in range(0, n, size)]
elif task == "format-table":
    from keeltoy.report import format_table

    assert format_table(["a", "b", "c"], []) == "a | b | c\n--+---+--"
    assert format_table(["a", "b", "c"], [["xx", "q", ""]]) == "a  | b | c\n---+---+--\nxx | q |"
elif task == "refactor-whitespace":
    from keeltoy.text import dedupe_whitespace, normalize_space

    for f in (dedupe_whitespace, normalize_space):
        assert f(" \n\ta\u2003b   c ") == "a b c"
        assert f("") == ""
elif task == "rename-format-row":
    from keeltoy import format_cells

    assert format_cells(["x", "y"], [3, 2]) == "x   | y "
    assert all("format_row" not in p.read_text() for p in Path("keeltoy").glob("*.py"))
elif task == "readme-slugify":
    import re

    text = Path("README.md").read_text()
    section = re.split(r"^## slugify\s*$", text, flags=re.M)[1].split("\n## ")[0].lower()
    assert all(word in section for word in ("hello-world", "lowercase", "ascii"))
elif task == "package-exports":
    import keeltoy
    from keeltoy.lists import chunk
    from keeltoy.numbers import mean, parse_int
    from keeltoy.report import format_table
    from keeltoy.text import slugify

    for f in (chunk, mean, parse_int, format_table, slugify):
        assert getattr(keeltoy, f.__name__) is f
else:
    raise ValueError(task)
print("ok", task)
