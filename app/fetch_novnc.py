"""Acquire the previous viewer's pinned noVNC package with registry SHA512 validation."""
import base64
import hashlib
import io
import json
from pathlib import Path
import tarfile
import urllib.request

metadata = json.load(urllib.request.urlopen('https://registry.npmjs.org/@novnc/novnc/1.7.0', timeout=30))
archive = urllib.request.urlopen(metadata['dist']['tarball'], timeout=30).read()
algorithm, expected = metadata['dist']['integrity'].split('-', 1)
if algorithm != 'sha512' or base64.b64encode(hashlib.sha512(archive).digest()).decode() != expected:
    raise SystemExit('noVNC archive integrity mismatch')
destination = Path(__file__).parent / 'static/novnc'
destination.mkdir(parents=True, exist_ok=True)
with tarfile.open(fileobj=io.BytesIO(archive), mode='r:gz') as source:
    for member in source.getmembers():
        if member.name.startswith('package/'):
            member.name = member.name[len('package/'):]
            if member.name:
                source.extract(member, destination, filter='data')
(Path(__file__).parent / 'novnc-integrity.json').write_text(json.dumps({'package': '@novnc/novnc', 'version': '1.7.0', 'integrity': metadata['dist']['integrity']}, indent=2) + '\n')
print('noVNC 1.7.0 downloaded and SHA512 verified')
