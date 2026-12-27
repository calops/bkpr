"""Find a label in Tesseract's reading of a screenshot."""

import csv
import io
from itertools import groupby
import re


def ocr_rows(data: bytes):
    return [row for row in csv.DictReader(io.StringIO(data.decode()), delimiter="\t", quoting=csv.QUOTE_NONE)
            if row["text"].strip()]


def label_control(words, label, left=0, top=0, *, beside=None, below=None):
    if beside:
        anchor = label_control(words, beside, left, top)
        if anchor is None:
            return None
        _, y, _, h = anchor["text_bounds"]
        words = [row for row in words if abs(top + int(row["top"]) + int(row["height"]) / 2 - (y + h / 2)) <= h]
    if below:
        name, distance = below
        anchor = label_control(words, name, left, top)
        if anchor is None:
            return None
        _, y, _, _ = anchor["text_bounds"]
        words = [row for row in words if 0 < top + int(row["top"]) - y <= distance]
    matches = label_matches(words, label)
    if len(matches) != 1:
        return None
    boxes = [tuple(int(row[key]) for key in ("left", "top", "width", "height")) for row in matches[0]]
    x0, y0 = left + min(x for x, _, _, _ in boxes), top + min(y for _, y, _, _ in boxes)
    x1, y1 = left + max(x + w for x, _, w, _ in boxes), top + max(y + h for _, y, _, h in boxes)
    return {"label": label, "text_bounds": [x0, y0, x1 - x0, y1 - y0], "tap": [(x0 + x1) // 2, (y0 + y1) // 2]}


def label_matches(words, label):
    line_id = ("page_num", "block_num", "par_num", "line_num")
    expected = "".join(label.casefold().split()).rstrip(".…")
    endpoint = re.fullmatch(r"\d{1,3}(?:\.\d{1,3}){3}:\d+", expected) is not None
    matches = []
    for _, group in groupby(words, key=lambda row: tuple(row[key] for key in line_id)):
        line = list(group)
        if endpoint:
            # OCR can join the server icon, SSH user, and exact address into one word.
            matches.extend([word] for word in line if re.search(
                rf"(?<![\d.]){re.escape(expected)}$", word["text"].rstrip(".…")))
            continue
        for start in range(len(line)):
            text = ""
            for end in range(start, len(line)):
                text += line[end]["text"].strip().casefold().rstrip(".…")
                # At native phone width Tesseract can read the trailing ellipsis as a dash.
                if text == expected or (label.endswith("…") and text.removesuffix("-") == expected):
                    matches.append(line[start:end + 1])
                    break
                if not expected.startswith(text):
                    break
    return matches
