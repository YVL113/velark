"""Prints the licences of everything that the programs are built from.

Usage: licenses.py PACKAGE... > LICENSES-OF-OTHERS.txt

Most of those licences ask that their text goes along with the program. A crate without
such a text is listed with what it says of itself. A crate that says nothing is an error.
"""
import json
import pathlib
import subprocess
import sys

TEXTS = ("licen", "copying", "notice", "copyright", "unlicense", "ofl", "ufl")


def cargo(*args):
    run = subprocess.run(["cargo", *args], check=True, stdout=subprocess.PIPE)
    return run.stdout.decode("utf-8")


def texts(folder):
    """The licence files of a crate, also those that lie beside a font."""
    for path in sorted(folder.rglob("*")):
        inside = path.relative_to(folder).parts
        named = path.name.lower().startswith(TEXTS)
        code = path.suffix.lower() in (".rs", ".py", ".toml", ".json", ".html")
        if named and not code and path.is_file() and "target" not in inside:
            yield "/".join(inside), path.read_text("utf-8", "replace").strip()


def main(programs):
    chosen = [word for program in programs for word in ("-p", program)]
    tree = cargo("tree", "--locked", *chosen, "-e", "normal,no-proc-macro",
                 "--prefix", "none", "-f", "{p}")
    used = {tuple(line.split()[:2]) for line in tree.splitlines() if line.strip()}
    crates = json.loads(cargo("metadata", "--locked", "--format-version", "1"))["packages"]
    # Those without a source are our own.
    others = [c for c in crates if c["source"] and (c["name"], "v" + c["version"]) in used]
    others.sort(key=lambda c: (c["name"], c["version"]))
    seen, out = {}, []
    for crate in others:
        title = f'{crate["name"]} {crate["version"]}'
        found = list(texts(pathlib.Path(crate["manifest_path"]).parent))
        if not crate["license"] and not found:
            sys.exit(f"{title} has no licence")
        out += ["", "=" * 78, title, f'Licence: {crate["license"] or "see below"}']
        out += [f'Source: {crate["repository"]}'] if crate["repository"] else []
        for name, text in found:
            # Many share the same text to the letter.
            first = seen.setdefault(text, f"{title}, {name}")
            same = first != f"{title}, {name}"
            out += ["", f"--- {name}" + (f": the same as {first}" if same else "")]
            out += [] if same else ["", text]
    head = [f"The programs contain parts of these {len(others)} works of others, and of the",
            "standard library of Rust (MIT OR Apache-2.0, https://github.com/rust-lang/rust)."]
    sys.stdout.reconfigure(encoding="utf-8", newline="\n")
    print("\n".join(head + out))


main(sys.argv[1:])
