"""Exercise the real server on a disposable CI database before and after restart."""

import argparse
import contextlib
import http.client
import json
import os
import socket
import subprocess
import tempfile
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from decimal import Decimal
from pathlib import Path
from threading import Barrier

POST = "CREATE JOURNAL 2024-01-01, 10.01, 'Deposit' DEBIT @bank, CREDIT @equity;"
FAILED_BATCH = POST.replace("10.01", "1000.00") + POST.replace("@equity", "@missing")
WORKERS = 8


@contextlib.contextmanager
def server(binary, backend, directory):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    with tempfile.TemporaryDirectory() as temp:
        config = Path(temp) / "server.toml"
        config.write_text(
            f'[server]\nhost="127.0.0.1"\nport={port}\n'
            f'[storage]\nbackend="{backend}"\n'
            f'sqlite_path={json.dumps(str(directory / "test.db"))}\n'
            f'postgres_url={json.dumps(os.environ["DBLENTRY_TEST_POSTGRES_URL"])}\n'
        )
        proc = subprocess.Popen(
            [binary, "--config", config, "--log-level", "error"],
            env={**os.environ, "TOKIO_WORKER_THREADS": "1"},
        )
        try:
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    raise RuntimeError(f"{backend} server exited during startup")
                try:
                    with socket.create_connection(("127.0.0.1", port), timeout=1):
                        break
                except OSError:
                    time.sleep(0.05)
            else:
                raise TimeoutError(f"{backend} server did not start")
            yield port
        finally:
            proc.kill()
            proc.wait(timeout=10)


def request(port, query, expect_error=False):
    with contextlib.closing(http.client.HTTPConnection("127.0.0.1", port, timeout=15)) as conn:
        conn.request("POST", "/api/v1/fql", query,
                     {"Content-Type": "text/plain", "Accept": "application/json"})
        response = conn.getresponse()
        data = json.load(response)
    if expect_error:
        if response.status < 400 or data["success"] or data["error"]["code"] != "ACCOUNT_NOT_FOUND":
            raise AssertionError(data)
    elif response.status != 200 or not data["success"]:
        raise AssertionError(data)
    return data


def exercise(port, entity):
    use = f"USE ENTITY '{entity}';"
    request(port, f"CREATE ENTITY '{entity}'; {use} CREATE ACCOUNT @bank ASSET;"
                  f"CREATE ACCOUNT @equity EQUITY; BEGIN; {POST} COMMIT;")
    start = Barrier(WORKERS, timeout=10)

    def write(i):
        start.wait()
        if i % 2:
            request(port, use + FAILED_BATCH, expect_error=True)
        else:
            request(port, use + POST)

    with ThreadPoolExecutor(max_workers=WORKERS) as pool:
        list(pool.map(write, range(WORKERS)))
    # The last failed batch must not leave the next acknowledged write uncommitted.
    request(port, use + FAILED_BATCH, expect_error=True)
    request(port, use + POST)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("phase", choices=["write", "verify"])
    parser.add_argument("directory", type=Path)
    parser.add_argument("--binary", default="target/release/dblentry")
    args = parser.parse_args()
    directory = args.directory.resolve()
    marker = directory / "entity"
    if args.phase == "write":
        directory.mkdir(parents=True, exist_ok=True)
        marker.write_text("restart" + uuid.uuid4().hex)
    entity = marker.read_text()
    for backend in ("sqlite", "postgres"):
        with server(args.binary, backend, directory) as port:
            if args.phase == "write":
                exercise(port, entity)
            result = request(port, f"USE ENTITY '{entity}'; GET balance(@bank, 2024-12-31) AS bank;")
            balance = Decimal(result["results"][0]["value"]["value"])
            expected = Decimal("10.01") * (2 + WORKERS // 2)
            if balance != expected:
                raise AssertionError(f"{backend} {args.phase}: {balance} != {expected}")
            print(backend, args.phase, balance)


if __name__ == "__main__":
    main()
