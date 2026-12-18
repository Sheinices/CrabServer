#!/usr/bin/env python3
"""Build a standalone HTML handbook and package its Markdown sources and examples."""

from pathlib import Path
import re
import shutil
import tempfile

from mobile_build import DIST, ROOT, archive, publish, run


def example(article, language, marker):
    source = (ROOT / "docs" / article).read_text(encoding="utf-8")
    blocks = re.findall(rf"^```{language}\n(.*?)^```$", source, re.MULTILINE | re.DOTALL)
    matches = [block for block in blocks if marker in block]
    if len(matches) != 1:
        raise ValueError(f"{article}: expected one {language} example containing {marker!r}")
    return matches[0]


def write_examples(directory):
    apple = directory / "apple"
    android = directory / "android"
    rust = directory / "my-player"
    linux = directory / "linux"

    manifest_header = (
        '[package]\n'
        'name = "my-player"\n'
        'version = "0.1.0"\n'
        'edition = "2024"\n\n'
    )
    files = {
        apple / "EmbeddedServer.swift": example("apple.md", "swift", "actor EmbeddedServer"),
        apple / "Playback.swift": example("apple.md", "swift", "func playFile"),
        android / "EmbeddedServer.kt": example("android.md", "kotlin", "object EmbeddedServer"),
        android / "Playback.kt": example("android.md", "kotlin", "fun playFile"),
        android / "build.gradle.kts.example": example("android.md", "kotlin", "dependencies {"),
        android / "network_security_config.xml": example(
            "android.md", "xml", "<network-security-config>"
        ),
        rust / "Cargo.toml": manifest_header + example("rust.md", "toml", "[dependencies]"),
        rust / "src/main.rs": example("rust.md", "rust", "async fn main"),
        linux / "crabserver.service": example("linux.md", "ini", "[Unit]"),
        linux / "crabserver.env.example": example("linux.md", "ini", "CRAB_LAN="),
        directory / "init_access.py": example("access.md", "python", "--hash-password"),
    }
    for path, content in files.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
    shutil.copyfile(ROOT / "scripts/install.py", linux / "CrabServer-install.py")


def package():
    run("node", "scripts/docs/build.cjs")
    with tempfile.TemporaryDirectory(dir=DIST) as temp:
        work = Path(temp)
        tree = work / "files"
        (tree / "docs").mkdir(parents=True)
        for name in ("README.md", "LICENSE"):
            shutil.copyfile(ROOT / name, tree / name)
        for source in (ROOT / "docs").glob("*.md"):
            shutil.copyfile(source, tree / "docs" / source.name)
        results = tree / "docs" / "benchmarks"
        results.mkdir()
        for source in (ROOT / "docs" / "benchmarks").glob("*.jsonl"):
            shutil.copyfile(source, results / source.name)

        # The comparison imports the process and HTTP helpers from check_memory.
        (tree / "scripts").mkdir()
        for name in ("compare_streaming.py", "check_memory.py"):
            shutil.copyfile(ROOT / "scripts" / name, tree / "scripts" / name)

        guide = "CrabServer-Guide.html"
        shutil.copyfile(DIST / guide, tree / guide)
        write_examples(tree / "examples")

        bundle = work / "CrabServer-Documentation.zip"
        archive(tree, bundle)
        publish(bundle)


if __name__ == "__main__":
    package()
