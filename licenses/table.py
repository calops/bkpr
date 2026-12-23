"""The components.toml entries of one output, shared by collect.py and check.py."""

from pathlib import Path
import tomllib  # Python 3.11

HERE = Path(__file__).resolve().parent
DESCRIPTION = ("name", "version", "license", "source", "statement")


def load():
    return tomllib.loads((HERE / "components.toml").read_text(encoding="utf-8"))


def expected(table, output):
    """Map each component of an output to its inventory record and its notice origins.

    Origins map the path inside the notices to (root name, relative path); an empty root
    name is this repository.
    """
    result = {}
    for key, component in sorted(table.items()):
        if output not in component["outputs"]:
            continue
        origins = {}
        for name in component["files"]:
            root, _, relative = name.rpartition(":")
            destination = f"components/{key}/{Path(relative).name}"
            if destination in origins:
                raise ValueError(f"{key}: two notices are named {Path(relative).name}")
            origins[destination] = (root, relative)
        record = {"id": key, "files": list(origins)}
        record.update({field: component.get(field, "") for field in DESCRIPTION})
        result[key] = (record, origins)
    return result
