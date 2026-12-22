## SPDX-FileCopyrightText: 2026 UNSW
##
## SPDX-License-Identifier: BSD-2-Clause

"""
Script that runs stress-test on a machine-locks-server instance using the CLI
client. It spawns a set of worker threads that acquire locks to
a machine, adding events to a global list on acquire and release.

The following invariants are tested by validating the event list:
- FIFO ordering of jobs
- Mutual exclusion over having access to machine
- Forward progress: no hanging/deadlocks
"""

import argparse
import os
import random
import re
import subprocess
import threading
from collections import deque
from dataclasses import dataclass, field
from datetime import datetime
from tempfile import NamedTemporaryFile
from time import sleep
from uuid import uuid4

# We must create the jobs within mutual exclusion because we do not know the
# order the server sees their creation
create_lock = threading.Lock()


@dataclass
class JobCreated:
    jobname: str
    timestamp: datetime = field(default_factory=datetime.now)


@dataclass
class JobCancelled:
    jobname: str
    timestamp: datetime = field(default_factory=datetime.now)


@dataclass
class JobAcquired:
    jobname: str
    timestamp: datetime = field(default_factory=datetime.now)


@dataclass
class JobReleased:
    timestamp: datetime = field(default_factory=datetime.now)


Event = JobCreated | JobCancelled | JobAcquired | JobReleased

EVENTS: list[list[Event]] = []


class Client:
    def __init__(self, path: str | None, port: int):
        self.path = path if path is not None else "machine-locks-client"
        self.port = port

    def spawn(self, args: list[str], blocking=True):
        args = [self.path, *args]
        env = os.environ | {
            "MACHINE_LOCKS_BASE_URL": f"http://localhost:{self.port}/",
            "MACHINE_LOCKS_DISABLE_AUTH": "true",
        }
        if blocking:
            try:
                subprocess.run(
                    args, env=env, check=True, capture_output=True, text=True
                )
            except subprocess.CalledProcessError as e:
                print(e.stderr)
                raise
        else:
            return subprocess.Popen(
                args,
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )

    def acquire_lock(self, jobname: str, machines: list[int], blocking=True):
        """Spawns a subcommand to acquire a lock"""
        with create_lock:
            process = self.spawn(
                [
                    "sem",
                    "acquire",
                    "--job-name",
                    jobname,
                    *(f"machine{machine}" for machine in machines),
                ],
                blocking=False,
            )

            for line in process.stdout:
                if match := re.search(r"Job created, id (\d+)", line):
                    timestamp = datetime.now()
                    for machine in machines:
                        EVENTS[machine].append(JobCreated(jobname, timestamp))
                    break

        if blocking:
            stdout, stderr = process.communicate()
            if process.returncode != 0:
                print(stderr)
                raise subprocess.CalledProcessError(
                    returncode=process.returncode,
                    cmd=process.args,
                    output=stdout,
                    stderr=stderr,
                )
            timestamp = datetime.now()
            for machine in machines:
                EVENTS[machine].append(JobAcquired(jobname, timestamp))
        return match.group(1), process

    def release_lock(
        self,
        id,
        machines: list[int],
    ):
        # Append the release event *before* the command.
        # This is sound because at the moment the client invokes the command
        # it is done with the lock. We need to do this because the waiting client
        # could be notified before the release.
        timestamp = datetime.now()
        for machine in machines:
            EVENTS[machine].append(JobReleased(timestamp))
        self.spawn(["sem", "release", id])


def jitter():
    sleep(random.random() * 0.01)


def spawn_server(server: str | None, port: int):
    try:
        os.remove("/tmp/machine-locks-stress-test.db")
        os.remove("/tmp/machine-locks-stress-test.db-wal")
        os.remove("/tmp/machine-locks-stress-test.db-shm")
    except FileNotFoundError:
        pass

    return subprocess.Popen(
        [server if server is not None else "machine-locks-server"],
        env=os.environ
        | {
            "DATABASE_URL": "sqlite:///tmp/machine-locks-stress-test.db",
            "DISABLE_AUTH": "true",
            "RUST_LOG": "info",
            "PORT": str(port),
        },
    )


def random_machines(num_machines: int):
    while (
        len(
            machines := [i for i in range(num_machines) if random.choice((True, False))]
        )
        == 0
    ):
        pass

    return machines


def test(client: Client, num_machines: int):
    # Pre-acquiring to ensure that the subsequent job can be cancelled
    outer_machines = random_machines(num_machines)
    id, _ = client.acquire_lock(uuid4().hex, outer_machines)
    jitter()

    # Sometimes test that can cancel another job
    if random.random() < 0.3:
        inner_machines = list(
            set(random_machines(num_machines)).union(set(outer_machines))
        )

        name = uuid4().hex
        _, task = client.acquire_lock(name, inner_machines, blocking=False)
        assert task is not None  # satisfy type checker
        jitter()

        task.terminate()
        timestamp = datetime.now()
        for machine in inner_machines:
            EVENTS[machine].append(JobCancelled(name, timestamp))
        jitter()

    client.release_lock(id, outer_machines)


def worker(client: Client, n: int, num_machines: int, worker_id: int):
    for i in range(n):
        print(f"Worker {worker_id}: Iteration {i}")
        test(client, num_machines)


def init_server(client: Client, num_machines: int):
    with NamedTemporaryFile(delete_on_close=False) as f:
        f.write(
            b"name\n" + "\n".join(f"machine{i}" for i in range(num_machines)).encode(),
        )
        f.close()
        client.spawn(["machines", "import-tsv", f.name])
        print(client.spawn(["machines", "list"], blocking=False).communicate())


class FifoViolatedError(Exception):
    """Raised when job is acquired out of FIFO order"""


class MutualExclusionError(Exception):
    """Raised when job is acquired before the lock is released"""


class IncompleteError(Exception):
    """Raised if there are pending jobs left"""


def validate_events(events: list[Event]):
    events.sort(key=lambda event: event.timestamp)

    exceptions = []
    # Removing an item from deque takes O(N) time, so instead use a set to just
    # skip cancelled elements
    pending_jobs: deque[str] = deque()
    cancelled_jobs: set[str] = set()

    active_job: str | None = None

    for event in events:
        match event:
            case JobCreated(jobname):
                pending_jobs.append(jobname)

            case JobAcquired(jobname):
                if active_job is not None:
                    exceptions.append(
                        MutualExclusionError("Lock has not yet been released", jobname)
                    )
                active_job = jobname

                # Skip cancelled jobs
                while (next := pending_jobs.popleft()) in cancelled_jobs:
                    pass

                # First non-cancelled job in queue should be this one
                if next != jobname:
                    exceptions.append(
                        FifoViolatedError(f"Expected {next} found {jobname}")
                    )

            case JobCancelled(jobname):
                cancelled_jobs.add(jobname)

            case JobReleased():
                if active_job is None:
                    exceptions.append(MutualExclusionError("Double unlock"))
                active_job = None

    # Clear out cancelled jobs
    while len(pending_jobs) > 0 and pending_jobs.popleft() in cancelled_jobs:
        pass

    if len(pending_jobs) > 0:
        exceptions.append(IncompleteError(pending_jobs))

    if exceptions:
        raise ExceptionGroup("Errors occured", exceptions)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--server-path", help="Path to the server binary")
    parser.add_argument("--client-path", help="Path to the client binary")
    parser.add_argument(
        "-w",
        "--num-workers",
        help="Number of concurrent workers",
        type=int,
        default=os.cpu_count(),
    )
    parser.add_argument(
        "-i",
        "--num-iters",
        help="Number of iterations in each worker",
        type=int,
        default=100,
    )
    parser.add_argument(
        "-m",
        "--num-machines",
        help="Number of machines to test with",
        type=int,
        default=10,
    )

    args = parser.parse_args()
    port = random.randint(49152, 65535)
    server = spawn_server(args.server_path, port)
    sleep(1)  # wait for server to spawn

    EVENTS += ([] for _ in range(args.num_machines))
    client = Client(args.client_path, port)
    init_server(client, args.num_machines)

    threads = [
        threading.Thread(
            target=worker, args=(client, args.num_iters, args.num_machines, i)
        )
        for i in range(args.num_workers)
    ]

    for thread in threads:
        thread.start()

    for thread in threads:
        thread.join()

    # By virtue of having completed the test, we have validated the forward progress invariant
    print("Completed. Validating events...")

    print(EVENTS)
    for machine in EVENTS:
        validate_events(machine)
    print("Passed.")

    server.terminate()
