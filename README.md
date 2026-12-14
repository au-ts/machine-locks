# machine-locks

Visit documentation for the [server](./machine_locks_server/README.md) or the
[client](./machine_locks_client/README.md) in their respective READMEs.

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
database.

Access to machines is governed via "jobs", which contain "tickets" to one or
more machines. Tickets sit in a FIFO queue per machine. The client posts a job
for one or more machines, then the server creates tickets for each machine and
then the client polls the server until the job reaches the acquire state. This
acquire state occurs when all tickets belonging to the job are at the front of
their respective queues. Once this happens, the client has exclusive access over
all machines specified in the job. Polling a job is done with HTTP long polling
(the server keeps open the connection for some time) to reduce overhead and
allow clients to acquire locks sooner.

Tickets are considered an implementation detail and are deliberately not
exposed by the server's API.

Consideration is also given to preventing deadlocks. Consider what a deadlock
scenario would look like:

```
    < Machines >
^   0 1 2 3 4 5
t   A A B A B B
v       A B
```

This diagram depicts the ticket queues for 6 machines (0 to 5), with two jobs A
and B. The vertical axis is the "timestamp" (note this is not a literal
timestamp as will be explained later) of the tickets. This scenario will create
a deadlock because neither A nor B will ever have all of its tickets at the
front of the queue. This can be visualised by creating a line joining all A
tickets to eachother and all B tickets to eachother, and observing the lines
cross.

Thus, this deadlock scenario can be avoided by having all tickets for a given
job having the same timestamp. So long as jobs have different timestamps, there
can never be a deadlock scenario where these lines cross, because either A is before
B for all ticket queues, or A is after B for all ticket queues.

Note that because SQLite timestamps are not monotonic, the "timestamp" used for
sorting the queue is the job ID which is `INTEGER PRIMARY KEY AUTOINCREMENT` and
thus monotonic.

This is preferable to the traditional deadlock avoidance strategy of imposing a
lock acquisition ordering because it preseves FIFO per-machine. Having to wait
for tickets to go to the front of the queue one at a time before posting the
tickets for the next machine would mean that jobs using only a later machine
could acquire before a group containing that machine could do so, violating FIFO
and making lock acquisition unfair.
