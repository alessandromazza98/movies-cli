#!/usr/bin/env python3
"""Export the client OpenAPI contract with the deployment's public origin."""
import argparse
import json
from pathlib import Path
from urllib.parse import urlsplit

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--server', required=True, help='Public HTTPS origin')
parser.add_argument('--output', required=True, type=Path)
args = parser.parse_args()
url = urlsplit(args.server)
if (url.scheme != 'https' or not url.hostname or url.username or url.password
        or url.query or url.fragment or url.path not in ('', '/')):
    parser.error('--server must be an HTTPS origin without credentials, path or query')
spec = json.loads((Path(__file__).resolve().parents[1] / 'openapi.json').read_text())
spec['servers'] = [{'url': args.server.rstrip('/')}]
args.output.write_text(json.dumps(spec, indent=2) + '\n')
