#!/usr/bin/env python3
"""Tells which images have to be built, from the content of each generator.

The tag of an image is a fingerprint of all that goes into it: the files of the generator, those of the workspace crates
it uses, its external dependencies as locked, the build profile, its Dockerfile and the platform. An image whose tag is already in the
registry is up to date.

usage: images.py tags            NAME_TAG=<fingerprint> lines, for the .env file of compose
       images.py missing [--all] JSON matrix of the images absent from the registry, or of all of them
"""

import base64
import hashlib
import json
import os
import sys
import tomllib
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
REGISTRY = "ghcr.io"
OWNER = "kevinbioj"
PREFIX = "gtfsrt-"
DISRUPTIONS = "gtfsrt-disruptions"
# That of the server. The workflow builds on a runner of the same architecture.
PLATFORM = "linux/arm64"
IGNORED = {"node_modules", "dist", "target", "data", "__pycache__", ".cache", ".state.json", ".env", ".DS_Store"}


def load(path):
    return tomllib.loads((ROOT / path).read_text())


def files_of(folder):
    """Every file of the folder, in a stable order."""
    for path in sorted((ROOT / folder).iterdir()):
        if path.name in IGNORED or path.suffix == ".pbf":
            continue
        if path.is_dir():
            yield from files_of(path)
        else:
            yield path


class Workspace:
    def __init__(self):
        self.manifest = load("Cargo.toml")
        self.members = {}
        for path in sorted([*ROOT.glob("crates/*/Cargo.toml"), *ROOT.glob("generators/*/Cargo.toml")]):
            self.members[tomllib.loads(path.read_text())["package"]["name"]] = path.parent
        self.locked = {}
        for package in load("Cargo.lock")["package"]:
            self.locked.setdefault(package["name"], []).append(package)

    def generators(self):
        folders = (path for path in self.members.values() if path.parent.name == "generators")
        return sorted(path.name for path in folders)

    def dependencies(self, name):
        """The locked packages that `name` uses, directly or not, itself included."""
        found, pending = {}, [self.locked[name][0]]
        while pending:
            package = pending.pop()
            key = (package["name"], package["version"], package.get("source", ""))
            if key in found:
                continue
            found[key] = package
            for dependency in package.get("dependencies", []):
                # "name", or "name version" if several versions are locked
                wanted, _, version = dependency.partition(" ")
                version = version.split(" ")[0]
                pending += [each for each in self.locked[wanted] if version in ("", each["version"])]
        return [found[key] for key in sorted(found)]

    def dockerfile(self, generator):
        """That of the disruptions crate if the generator uses it, as it has an administration to build."""
        uses_disruptions = any(package["name"] == DISRUPTIONS for package in self.dependencies(PREFIX + generator))
        return f"crates/{DISRUPTIONS.removeprefix(PREFIX)}/Dockerfile" if uses_disruptions else "Dockerfile"

    def fingerprint(self, generator):
        digest = hashlib.sha256()

        def add(label, content):
            for part in (label.encode(), content):
                digest.update(len(part).to_bytes(8, "big"))
                digest.update(part)

        def add_json(label, value):
            add(label, json.dumps(value, sort_keys=True).encode())

        add("platform", PLATFORM.encode())
        add("Dockerfile", (ROOT / self.dockerfile(generator)).read_bytes())
        add(".dockerignore", (ROOT / ".dockerignore").read_bytes())

        # Versions and features are set in the root manifest: only those of the dependencies in use matter.
        shared = dict(self.manifest["workspace"])
        requirements = shared.pop("dependencies")
        shared.pop("members")
        add_json("workspace", shared)
        add_json("profile", self.manifest.get("profile", {}))

        for package in self.dependencies(PREFIX + generator):
            name = package["name"]
            add_json("package", [name, package["version"], package.get("source"), package.get("checksum")])
            if name in requirements:
                add_json("requirement", requirements[name])
            if "source" not in package:
                for path in files_of(self.members[name]):
                    add(path.relative_to(ROOT).as_posix(), path.read_bytes())
        return digest.hexdigest()[:16]


def is_published(generator, tag):
    """Whether the registry has the image. GITHUB_TOKEN gives access to private packages."""
    repository = f"{OWNER}/{PREFIX}{generator}"
    request = urllib.request.Request(f"https://{REGISTRY}/token?service={REGISTRY}&scope=repository:{repository}:pull")
    if token := os.environ.get("GITHUB_TOKEN"):
        credentials = base64.b64encode(f"{OWNER}:{token}".encode()).decode()
        request.add_header("Authorization", f"Basic {credentials}")
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            access = json.load(response)["token"]
        accepted = "application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json"
        headers = {"Authorization": f"Bearer {access}", "Accept": accepted}
        url = f"https://{REGISTRY}/v2/{repository}/manifests/{tag}"
        with urllib.request.urlopen(urllib.request.Request(url, headers=headers, method="HEAD"), timeout=30):
            return True
    except urllib.error.HTTPError as error:
        # A package that was never published is refused rather than not found.
        if error.code in (401, 403, 404):
            return False
        raise


def main(arguments):
    workspace = Workspace()
    tags = {generator: workspace.fingerprint(generator) for generator in workspace.generators()}
    match arguments:
        case ["tags"]:
            for generator, tag in tags.items():
                print(f"{generator.upper()}_TAG={tag}")
        case ["missing", *options] if options in ([], ["--all"]):
            images = [
                {
                    "generator": generator,
                    "tag": tag,
                    "platform": PLATFORM,
                    "image": f"{REGISTRY}/{OWNER}/{PREFIX}{generator}:{tag}",
                    "dockerfile": workspace.dockerfile(generator),
                }
                for generator, tag in tags.items()
                if options or not is_published(generator, tag)
            ]
            print(json.dumps(images))
        case _:
            sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv[1:])
