#!/usr/bin/env python3
"""The fuzz corpus from night to night, kept as an artifact (nightly.yml).

    fuzz-corpus.py fetch TARGET    puts the newest corpus of an earlier night into
                                   fuzz/corpus/TARGET, beside the seeds that are there
    fuzz-corpus.py trim TARGET MB  keeps what is not a seed within MB megabytes, the
                                   smallest files first

What comes in is only what this repository's own master made: an artifact named
`fuzz-corpus-TARGET` whose run was of the branch `master` of this repository, not a
fork's and not a pull request's. The night uploads it only from `master`, and only
after the target reached its floors (`fuzz/floors.txt`). A corpus that cannot be
fetched is a warning, not a failed night: the target starts from its seeds.
It needs GITHUB_TOKEN with `actions: read` and GITHUB_REPOSITORY.
"""
import io
import json
import os
import subprocess
import sys
import urllib.error
import urllib.request
import zipfile

API = "https://api.github.com"
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


class Stay(urllib.request.HTTPRedirectHandler):
    """Does not follow a redirect: the download address needs no token, and must not get it."""

    def redirect_request(self, *args, **kwargs):
        return None


def get(url, token=True, follow=True):
    headers = {"Accept": "application/vnd.github+json", "X-GitHub-Api-Version": "2022-11-28"}
    if token:
        headers["Authorization"] = "Bearer " + os.environ["GITHUB_TOKEN"]
    opener = urllib.request.build_opener() if follow else urllib.request.build_opener(Stay)
    with opener.open(urllib.request.Request(url, headers=headers), timeout=120) as reply:
        return reply.read()


def newest(target, repository):
    """The artifact of this repository's master that is the newest and has not expired."""
    mine = json.loads(get(f"{API}/repos/{repository}"))["id"]
    listed = json.loads(get(f"{API}/repos/{repository}/actions/artifacts?name=fuzz-corpus-{target}&per_page=50"))
    good = [
        a
        for a in listed["artifacts"]
        if not a["expired"]
        and a["name"] == f"fuzz-corpus-{target}"
        and a["workflow_run"]["head_branch"] == "master"
        and a["workflow_run"]["head_repository_id"] == mine
    ]
    return max(good, key=lambda a: a["created_at"], default=None)


def fetch(target):
    repository = os.environ["GITHUB_REPOSITORY"]
    try:
        found = newest(target, repository)
        if found is None:
            print(f"no corpus of an earlier night for {target}: it starts from its seeds")
            return 0
        url = f"{API}/repos/{repository}/actions/artifacts/{found['id']}/zip"
        try:
            get(url, follow=False)
            raise RuntimeError("the download address did not redirect")
        except urllib.error.HTTPError as redirect:
            if redirect.code not in (301, 302, 303, 307, 308):
                raise
            address = redirect.headers["Location"]
        data = get(address, token=False)
    except Exception as why:  # a night is not lost for a corpus
        print(f"::warning::no corpus for {target}: {why}")
        return 0
    into = os.path.join(ROOT, "fuzz", "corpus", target)
    os.makedirs(into, exist_ok=True)
    added = 0
    with zipfile.ZipFile(io.BytesIO(data)) as zipped:
        for name in zipped.namelist():
            # Flat names only: the files are hashes, and nothing may leave the folder.
            if name.endswith("/") or "/" in name or name.startswith("."):
                continue
            path = os.path.join(into, name)
            if not os.path.exists(path):
                with open(path, "wb") as f:
                    f.write(zipped.read(name))
                added += 1
    print(f"{target}: {added} files from the corpus of {found['created_at']} (run {found['workflow_run']['id']})")
    return 0


def trim(target, megabytes):
    folder = os.path.join("fuzz", "corpus", target)
    seeds = set(
        subprocess.run(["git", "ls-files", "--", folder], cwd=ROOT, capture_output=True, text=True, check=True)
        .stdout.split()
    )
    files = []
    for name in os.listdir(os.path.join(ROOT, folder)):
        relative = os.path.join(folder, name)
        if relative not in seeds:
            files.append((os.path.getsize(os.path.join(ROOT, relative)), relative))
    files.sort()
    total, limit, kept = 0, int(megabytes * 1024 * 1024), 0
    for size, relative in files:
        if total + size > limit:
            os.remove(os.path.join(ROOT, relative))
        else:
            total += size
            kept += 1
    print(f"{target}: {kept} of {len(files)} files kept, {total} bytes (limit {limit})")
    return 0


def main(argv):
    if len(argv) == 3 and argv[1] == "fetch":
        return fetch(argv[2])
    if len(argv) == 4 and argv[1] == "trim":
        return trim(argv[2], float(argv[3]))
    print(__doc__)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv))
