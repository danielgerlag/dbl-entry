"""Exercise the real server on a disposable CI database before and after restart."""

import argparse
import contextlib
import http.client
import json
import os
import socket
import sqlite3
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
def server(binary, backend, directory, auth=False):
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
        if auth:
            with config.open("a") as f:
                f.write("[auth]\nenabled=true\n")
                for credential in ("one", "two"):
                    f.write(f'[[auth.api_keys]]\nname="shared"\nrole="admin"\nkey="{credential}"\n')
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


def probe(port, path, expected):
    with contextlib.closing(http.client.HTTPConnection("127.0.0.1", port, timeout=5)) as conn:
        conn.request("GET", path)
        response = conn.getresponse()
        data = json.load(response)
        if response.status != expected or data["status"] != ("ok" if expected == 200 else "unavailable"):
            raise AssertionError((path, expected, response.status, data))


def check_probes(binary, backend):
    # Use a fresh SQLite file. The PostgreSQL CI database is disposable.
    with tempfile.TemporaryDirectory() as tmp, server(binary, backend, Path(tmp), auth=True) as port:
        probe(port, "/health", 200)
        probe(port, "/ready", 200)
        if backend == "sqlite":
            with contextlib.closing(sqlite3.connect(Path(tmp) / "test.db")) as db:
                db.execute("ALTER TABLE entities RENAME TO unavailable")
                probe(port, "/ready", 503)
                probe(port, "/health", 200)
                db.execute("ALTER TABLE unavailable RENAME TO entities")
        elif backend == "postgres":
            # Keep the read blocked past the readiness deadline. The server
            # runs with one async worker so a blocking handler would stall it.
            with subprocess.Popen(
                ["psql", "-XAtq", "-v", "ON_ERROR_STOP=1", os.environ["DBLENTRY_TEST_POSTGRES_URL"]],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
            ) as blocker:
                try:
                    blocker.stdin.write("BEGIN; LOCK TABLE entities IN ACCESS EXCLUSIVE MODE; SELECT 1;\n")
                    blocker.stdin.flush()
                    if blocker.stdout.readline().strip() != "1":
                        raise AssertionError("could not lock entities")
                    probe(port, "/ready", 503)
                    probe(port, "/health", 200)
                finally:
                    blocker.communicate("ROLLBACK;\n", timeout=10)
        probe(port, "/ready", 200)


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


def keyed(port, key, script, structured=True, credential=None):
    headers = {"Content-Type": "text/plain", "Idempotency-Key": key}
    if credential:
        headers["X-API-Key"] = credential
    if structured:
        headers["Accept"] = "application/json"
    with contextlib.closing(http.client.HTTPConnection("127.0.0.1", port, timeout=15)) as conn:
        conn.request("POST", "/api/v1/fql", script, headers)
        response = conn.getresponse()
        data = json.load(response)
        if response.getheader("Idempotency-Key") != key:
            raise AssertionError("missing echoed key")
        return response.status, data


def verify_retries(args, backend, directory, port, entity):
    # Two separate processes must agree on one winner, even after a restart.
    use = f"USE ENTITY '{entity}';"
    script = use + POST + "GET balance(@bank, 2024-12-31) AS bank;"
    key = entity + "-deposit"
    receipt = directory / (backend + "-receipt.json")
    text_key = entity + "-text"
    if args.phase == "write":
        status, data = keyed(port, key, use + FAILED_BATCH)
        if status != 404 or data["error"]["code"] != "ACCOUNT_NOT_FOUND":
            raise AssertionError((status, data))
        if backend == "sqlite":
            # Another process holds the writer lock past SQLite’s busy timeout.
            with contextlib.closing(sqlite3.connect(directory / "test.db")) as db:
                db.execute("BEGIN IMMEDIATE")
                try:
                    if keyed(port, key, script)[0] != 409:
                        raise AssertionError("busy receipt should be retryable")
                finally:
                    db.rollback()
                # Force a failure between the journal insert and outer COMMIT.
                db.execute("CREATE TRIGGER fail_receipt BEFORE UPDATE OF response ON dblentry_receipts "
                           "BEGIN SELECT RAISE(ABORT, 'receipt unavailable'); END")
                try:
                    if keyed(port, key, script)[0] != 500:
                        raise AssertionError("acknowledged a write without its receipt")
                finally:
                    db.execute("DROP TRIGGER fail_receipt")
        with server(args.binary, backend, directory) as second:
            start = Barrier(2, timeout=10)

            def race(target):
                start.wait()
                return keyed(target, key, script)

            with ThreadPoolExecutor(max_workers=2) as pool:
                replies = sorted(pool.map(race, [port, second]), key=lambda reply: reply[0])
            if [r[0] for r in replies] != [200, 208] or replies[0][1] != replies[1][1]:
                raise AssertionError(replies)
            receipt.write_text(json.dumps(replies[0][1]))
        status, _ = keyed(port, text_key, use + POST, structured=False)
        if status != 200:
            raise AssertionError(status)

    # The first response contains a now-outdated balance. A new query or
    # a duplicate posting cannot reproduce it.
    status, data = keyed(port, key, script)
    if status != 208 or data != json.loads(receipt.read_text()):
        raise AssertionError((status, data))
    if keyed(port, key, use + POST)[0] != 409:
        raise AssertionError("different body reused a completed key")
    if keyed(port, text_key, use + POST)[0] != 409:
        raise AssertionError("reused key with different response format")
    if keyed(port, text_key, use + POST, structured=False)[0] != 208:
        raise AssertionError("text response was not replayed")


def check_http(port, path, body, expected, key=None, credential=None):
    headers = {"Accept": "application/json"}
    if isinstance(body, str):
        headers["Content-Type"] = "text/plain"
    else:
        headers["Content-Type"] = "application/json"
        body = json.dumps(body)
    if key is not None:
        headers["Idempotency-Key"] = key
    if credential:
        headers["X-API-Key"] = credential
    with contextlib.closing(http.client.HTTPConnection("127.0.0.1", port, timeout=15)) as conn:
        conn.request("POST", path, body, headers)
        res = conn.getresponse()
        data = json.load(res)
        if res.status != expected or (key and res.getheader("Idempotency-Key") != key):
            raise AssertionError((path, expected, res.status, data))
        return data


BATCH = "/api/v1/fql/batch"


def batch(*scripts, transaction=True):
    return {"transaction": transaction, "statements": [
        {"id": str(i), "fql": text} for i, text in enumerate(scripts)
    ]}


def check_statuses(port, entity):
    use = f"USE ENTITY '{entity}';"
    request(port, f"CREATE ENTITY '{entity}'; {use} CREATE ACCOUNT @bank ASSET; CREATE ACCOUNT @equity EQUITY;")
    for fql, status in [
        ("INVALID COMMAND;", 400), ("GET missing_function() AS result;", 400),
        ("GET balance(@absent,2024-01-01) AS result;", 404),
        ("SPLIT @absent 2 FOR 1 2024-01-01;", 404),
        ("SPLIT @bank 2 FOR 1 2024-01-01;", 422),
        ("CREATE ACCOUNT @bank ASSET;", 409), (f"CREATE ENTITY '{entity}';", 409),
        (POST.replace("CREDIT @equity", "CREDIT @equity 9.99"), 422),
    ]:
        for path in ("/fql", "/api/v1/fql", BATCH):
            body = batch(use, fql) if path == BATCH else use + fql
            if check_http(port, path, body, status)["success"]:
                raise AssertionError((path, status))
    check_http(port, "/api/entities", {"name": entity}, 409)
    check_http(port, "/api/accounts", {"id": "!", "account_type": "ASSET"}, 400)
    check_http(port, BATCH, batch(use, POST), 400, "")


def check_batches(port, entity, phase, directory):
    use = f"USE ENTITY '{entity}';"
    balance = "GET balance(@bank,2024-12-31) AS amount;"
    if phase == "write":
        check_statuses(port, entity)
    for atomic in (True, False):
        key = entity + str(atomic)
        receipt = directory / (key + ".json")
        # The atomic transaction spans entries. Partial batches isolate each script.
        payload = (batch(use, "BEGIN;", POST, "ROLLBACK;", POST, balance) if atomic else
                   batch(use + "BEGIN;" + POST + "ROLLBACK;" + POST,
                         use + FAILED_BATCH, "INVALID;", use + balance, transaction=False))
        if phase == "write":
            check_http(port, BATCH, batch(use, FAILED_BATCH), 404, key)
            data = check_http(port, BATCH, payload, 200, key)
            if data["success"] != atomic or data["metadata"]["journals_created"] != 1:
                raise AssertionError(data)
            if not atomic and [r.get("status") for r in data["results"]] != [None, 404, 400, None]:
                raise AssertionError(data)
            receipt.write_text(json.dumps(data))
        if check_http(port, BATCH, payload, 208, key) != json.loads(receipt.read_text()):
            raise AssertionError("batch result changed on replay")
        check_http(port, BATCH, batch(use, POST + POST), 409, key)
        check_http(port, "/api/v1/fql", use + POST, 409, key)
    result = request(port, use + balance)
    if Decimal(result["results"][0]["value"]["value"]) != Decimal("20.02"):
        raise AssertionError(result)


def check_callers(binary, directory, backend, key):
    with server(binary, backend, directory, auth=True) as port:
        for caller in ("one", "two"):
            if keyed(port, key, "INVALID COMMAND;", credential=caller)[0] != 400:
                raise AssertionError("bad syntax was accepted")
            if keyed(port, key, FAILED_BATCH, credential=caller)[0] != 404:
                raise AssertionError("failed script was accepted")
            query = "GET 1 AS result;"
            for expected in (200, 208):
                check_http(port, BATCH, batch(query), expected, key + "-batch", caller)
            for expected in (200, 208):
                actual, data = keyed(port, key, query, credential=caller)
                if actual != expected:
                    raise AssertionError((backend, caller, expected, actual, data))
            if keyed(port, key, "GET 2 AS result;", credential=caller)[0] != 409:
                raise AssertionError("reused key with another request")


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
    if args.phase == "write":
        for backend in ("memory", "sqlite", "postgres"):
            check_probes(args.binary, backend)
            check_callers(args.binary, directory, backend, entity + "-deposit")
        with server(args.binary, "memory", directory) as port:
            check_batches(port, entity + "memory", args.phase, directory)
    for backend in ("sqlite", "postgres"):
        with server(args.binary, backend, directory) as port:
            if args.phase == "write":
                exercise(port, entity)
                check_http(port, "/api/v1/fql",
                           f"BEGIN; CREATE ENTITY '{entity}gone'; USE ENTITY '{entity}gone'; ROLLBACK; "
                           f"CREATE ACCOUNT @bank ASSET; CREATE ACCOUNT @equity EQUITY; {POST}", 404)
            else:
                check_http(port, "/api/v1/fql", f"USE ENTITY '{entity}gone';", 404)
                fresh = request(port, f"CREATE ENTITY '{entity}gone'; USE ENTITY '{entity}gone'; "
                                      "GET account_count() AS n;")
                if fresh["results"][0]["value"]["value"] != 0:
                    raise AssertionError(fresh)
            verify_retries(args, backend, directory, port, entity)
            check_batches(port, entity + backend, args.phase, directory)
            result = request(port, f"USE ENTITY '{entity}'; GET balance(@bank, 2024-12-31) AS bank;")
            balance = Decimal(result["results"][0]["value"]["value"])
            expected = Decimal("10.01") * (4 + WORKERS // 2)
            if balance != expected:
                raise AssertionError(f"{backend} {args.phase}: {balance} != {expected}")
            print(backend, args.phase, balance)


if __name__ == "__main__":
    main()
