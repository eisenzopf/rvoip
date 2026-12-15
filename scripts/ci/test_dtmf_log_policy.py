"""Library log statements must not contain DTMF digits: callers key in PINs and
card numbers."""

from __future__ import annotations

import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
LOG_MACRO = re.compile(
    r"\b(?:trace|debug|info|warn|error|event|(?:trace|debug|info|warn|error)?_?span)!\s*\("
)
STRING = re.compile(r'"(?:\\.|[^"\\])*"', re.S)
# `digit`, `digits`, `notification.digit`, `digits_for_task`, `{digit}`, but not
# `digits.len()`, `digits.chars().count()`, `digit_count` or `inter_digit_ms`.
DIGIT = re.compile(r"\bdigits?(?:_for_\w+)?\b(?!\s*=)(?!\.(?:len|chars\(\)\.count)\(\))")
INLINE = re.compile(r"\{digits?(?::[^}]*)?\}")


def digit_logs(source: str) -> list[int]:
    """Line numbers of log statements that pass a digit."""
    lines = []
    for match in LOG_MACRO.finditer(source):
        depth, end, in_string = 1, match.end(), False
        while depth and end < len(source):
            char = source[end]
            if in_string:
                if char == "\\":
                    end += 1
                elif char == '"':
                    in_string = False
            elif char == '"':
                in_string = True
            else:
                depth += (char == "(") - (char == ")")
            end += 1
        body = source[match.end() : end]
        if DIGIT.search(STRING.sub('""', body)) or INLINE.search(body):
            lines.append(source.count("\n", 0, match.start()) + 1)
    return lines


class DtmfLogPolicyTests(unittest.TestCase):
    def test_the_scan_recognises_digit_values_only(self) -> None:
        for bad in (
            'info!("got \'{}\' (x)", digit);',
            'debug!(?src, digits = %digits_for_task, "sent");',
            'tracing::info!(\n"{} {}",\nnotification.digit, id);',
            'warn!("dropped {digit}");',
        ):
            self.assertEqual(digit_logs(bad), [1], bad)
        for good in (
            'info!(digit_count = digits.chars().count(), inter_digit_ms, "queued");',
            'warn!("buffer full for {}; dropping a digit", id);',
        ):
            self.assertEqual(digit_logs(good), [], good)

    def test_library_code_does_not_log_dtmf_digits(self) -> None:
        found = []
        for path in sorted((ROOT / "crates").glob("**/src/**/*.rs")):
            relative = path.relative_to(ROOT)
            if {"target", "examples", "tests"} & set(relative.parts):
                continue
            found += [f"{relative}:{line}" for line in digit_logs(path.read_text("utf-8"))]
        self.assertEqual(found, [], "these log statements include DTMF digits")


if __name__ == "__main__":
    unittest.main()
