# machine-locks

## Testing

Run the script in `tests/stress_test.py`:

```bash
python test/stress_test.py --help
```

Running with no options spawns as many workers as the number of your machine's
logical cores, with 100 iterations each. Each iteration acquires and releases a lock,
optionally also starting a job and then cancelling it in between. The script creates
a sequence of events across all worker threads and validates the following invariants:

- FIFO ordering of jobs
- Mutual exclusion over having access to machine
- Forward progress: no hanging/deadlocks

## Design

This repository is split into a HTTP server and a CLI client to be called by
both `mq.sh` and `iq.sh`. All server state (machines, lock status) is stored in
a SQLite database, the server program itself is a stateless interface to that
database. Access to machines is governed in a FIFO fashion, where a client
posts a 'job' for a machine, then can poll that job until it is ready, and then
release the job. This also means a single user can push multiple jobs to run in
succession, which was not possible in the old locking interface. Polling a job
is done with HTTP long polling (the server keeps open the connection for some time)
to reduce overhead and allow clients to acquire locks sooner.

Visit documentation for the [server](./machine_locks_server/README.md) or the
[client](./machine_locks_client/README.md) in their respective READMEs.
