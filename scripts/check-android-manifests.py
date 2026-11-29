#!/usr/bin/env python3
"""Pre-merge check for AndroidManifest conflicts that fail :app manifest merger.

The Gradle manifest merger fuses <provider> elements that share the same
android:name across the app and library modules, then fails when their
authorities or meta-data collide (this broke the v0.1.39 Android build when
tauri-plugin-mobile-history reused androidx.core.content.FileProvider).

This script statically checks the same class of conflict without needing an
Android SDK: it collects every AndroidManifest.xml that participates in the
merge — the app module, local crates/tauri-plugin-*/android modules, and any
registry-fetched tauri plugin manifests — and fails when:

  1. the same provider android:name is declared by more than one manifest
     (the merger would fuse them into one provider and collide), or
  2. two providers use the same android:authorities value.

It is a targeted regression check, not a full merger replacement; run the
real Gradle build for release validation.
"""

import sys
import tarfile
import xml.etree.ElementTree as ET
from pathlib import Path

ANDROID = "{http://schemas.android.com/apk/res/android}"
MANIFEST_SUFFIX = "android/src/main/AndroidManifest.xml"


def manifest_paths(root: Path) -> list[Path]:
    paths = [root / "crates/art-term-gui/gen/android/app/src/main/AndroidManifest.xml"]
    paths += sorted(root.glob("crates/tauri-plugin-*/android/src/main/AndroidManifest.xml"))
    cargo_home = Path.home() / ".cargo"
    paths += sorted(cargo_home.glob(f"registry/src/*/*/{MANIFEST_SUFFIX}"))
    return [p for p in paths if p.is_file()]


def registry_manifest_xml(root: Path) -> list[tuple[str, bytes]]:
    """Extract AndroidManifest.xml from cached tauri*.crate archives.

    `cargo fetch` only downloads .crate archives (registry/cache), it does
    not unpack registry/src — reading the manifests straight from the
    archives keeps this check runnable without compiling anything.
    """
    # Only crates actually in Cargo.lock participate in the merge; stale
    # .crate archives from older resolutions must not cause false hits.
    locked = set()
    lock = root / "Cargo.lock"
    if lock.is_file():
        name = version = None
        for line in lock.read_text().splitlines():
            line = line.strip()
            if line == "[[package]]":
                name = version = None
            elif line.startswith("name = ") and '"' in line:
                name = line.split('"')[1]
            elif line.startswith("version = ") and '"' in line:
                version = line.split('"')[1]
                if name and version and name.startswith("tauri"):
                    locked.add(f"{name}-{version}")
    extracted = {
        package.name
        for package in (Path.home() / ".cargo/registry/src").glob("*/*/")
        if package.is_dir()
    }
    found = []
    for archive in sorted((Path.home() / ".cargo/registry/cache").glob("*/*.crate")):
        package_id = archive.name[: -len(".crate")]
        if package_id not in locked or package_id in extracted:
            continue
        try:
            with tarfile.open(archive) as tar:
                for member in tar.getmembers():
                    if member.name.endswith(MANIFEST_SUFFIX) and member.isfile():
                        found.append((f"{archive.name}:{member.name}", tar.extractfile(member).read()))
        except (tarfile.TarError, OSError) as error:
            print(f"warning: cannot read {archive}: {error}", file=sys.stderr)
    return found


def providers(source: str, data: bytes) -> list[dict]:
    try:
        tree = ET.fromstring(data)
    except ET.ParseError as error:
        print(f"error: cannot parse {source}: {error}", file=sys.stderr)
        sys.exit(2)
    found = []
    for provider in tree.iter("provider"):
        found.append(
            {
                "name": provider.get(ANDROID + "name"),
                "authorities": provider.get(ANDROID + "authorities"),
                "meta": [
                    (m.get(ANDROID + "name"), m.get(ANDROID + "resource"))
                    for m in provider.iter("meta-data")
                ],
            }
        )
    return found


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    sources: list[tuple[str, bytes]] = []
    for path in manifest_paths(root):
        sources.append((str(path), path.read_bytes()))
    sources += registry_manifest_xml(root)

    by_name: dict[str, list[tuple[str, dict]]] = {}
    by_authority: dict[str, list[tuple[str, dict]]] = {}
    for source, data in sources:
        for provider in providers(source, data):
            if provider["name"]:
                by_name.setdefault(provider["name"], []).append((source, provider))
            if provider["authorities"]:
                by_authority.setdefault(provider["authorities"], []).append((source, provider))

    def display(source: str) -> str:
        path = Path(source.split(":", 1)[0])
        try:
            return str(path.relative_to(root))
        except ValueError:
            return source

    failures = 0
    for name, entries in sorted(by_name.items()):
        files = {display(s) for s, _ in entries}
        if len(files) > 1:
            print(f"FAIL: provider {name!r} declared in multiple manifests (merger would fuse them):")
            for source, _ in entries:
                print(f"  - {display(source)}")
            print("  Give each library provider a distinct android:name (e.g. a FileProvider subclass).")
            failures += 1
    for authority, entries in sorted(by_authority.items()):
        names = {p["name"] for _, p in entries}
        if len(names) > 1:
            print(f"FAIL: provider authorities {authority!r} shared by different providers: {sorted(names)}")
            failures += 1

    if failures:
        return 1
    total = sum(len(v) for v in by_name.values())
    print(f"OK: {total} provider declarations across {len(sources)} manifests, no merge conflicts.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
