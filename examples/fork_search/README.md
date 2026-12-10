# Fork search

This example tests OTP applications by taking checkpoints of running VMs
and trying different commands in each restored copy. Each copy is a fork.
A checkpoint saves the VM's private filesystem and its memory, including
messages still in process mailboxes. If a fork exposes a bug, the search
saves its starting checkpoint and commands for replay.

Both [guest applications](guest) have a deliberate bug and a mode that
fixes it.

## Bank: one checkpoint, two outcomes

In the example bank, a transfer debits the sender with a call and sends the
receiver a credit with a cast. Each account is a GenServer with its balance
stored in an ETS table. If an account process dies, its supervisor starts a
new process with the stored balance and an empty mailbox.

Suppose account 2 is suspended with `:sys.suspend/1` before account 1
transfers 10 units to it. Suspending the receiver keeps the credit in its
mailbox. A checkpoint taken after the debit and while the credit is still
queued gives the search two ways to continue.

```text
Checkpoint: account 1 debited 10, account 2 suspended with the credit queued
├── Restore → resume account 2 → credit applied → total balance unchanged
└── Restore → kill account 2   → mailbox lost   → total balance short by 10
```

Run the search from the repository root in `nix develop`. For a fresh
checkout, [configure the binary cache](../../host/guides/development.md#binary-cache)
and run `just deps` first.

```sh
just fork-search bank
```

The search runs a bank with 1,000 accounts. It tries transfers, suspends
and resumes accounts, and kills account processes. An invariant is a rule
the application should uphold. In this bank, the total balance should stay
constant after pending transfers finish.

### Reading the bank report

This failure report is from one run, with the output path shortened.

```text
Invariant violated in a fork of a depth-2 checkpoint:
  money is not conserved: total 99963, expected 100000

Commands that led to the checkpoint:
  checkpoint #7:
    kill account 501's process
    suspend account 38 (:sys.suspend)
    burst: 12 random concurrent transfers
  checkpoint #13:
    kill account 38's process
    suspend account 187 (:sys.suspend)
    transfer #240000: 16 from account 737 to account 187

Commands the fork ran:
  transfer #290000: 21 from account 106 to account 187
  kill account 187's process
  wait 17 ms

Trying a shorter reproduction...
  commands: 3 -> 1
  still fails after retire every idle account except [187]

Replay commands (violation in 10/10 runs):
  retire every idle account except [187]
  kill account 187's process

State before the invariant check:
  187: process %{id: 187, balance: 100}, stored_balance 100

Violations on the final replay:
  money is not conserved: total 99984, expected 100000

Saved the starting checkpoint and replay commands to /tmp/.../failure
To replay, run just fork-search repro '/tmp/.../failure'
```

**Commands that led to the checkpoint** shows how the search reached
checkpoint #13. It already contains a queued credit of 16 units for
account 187. Under **Commands the fork ran**, the fork queues another 21
units and kills the receiver. The shorter replay can still lose the
original 16 units by killing the receiver.

The starting checkpoint has depth 0. A checkpoint saved from a fork has
depth one greater than the checkpoint that fork restored. Checkpoint #13
has depth 2 because it came from a fork of checkpoint #7, which came from
a fork of the starting checkpoint.

To replay the failure, run the command from the last line of the report.
It restores the saved checkpoint (#13 in this example) and runs the replay
commands. Replace `FAILURE_DIR` with the path printed by your run.

```sh
just fork-search repro FAILURE_DIR
```

Run `just fork-search bank --mode fixed` to try the corrected bank. It
credits the receiver with a call and retries if needed. Each transfer ID
can be credited only once. `No invariant violated (passed).` means the run
reached its time budget without finding a violation.

## How the search works

1. Boot the application, run a short initial workload, and save a checkpoint.
   That checkpoint is the first entry in the pool of starting points, called
   the corpus.
2. Pick the checkpoint with the fewest previous forks. On ties, prefer the
   deepest checkpoint, then the newest. Restore that checkpoint 12 times
   per round, with up to `--workers` forks running at a time (six by default).
   Each fork runs `--steps` commands (three by default). Before each
   command, the host reads the guest's state and makes a seeded random
   choice. For example, the bank search sometimes targets accounts that
   are suspended or have queued messages.
3. Before checking the result, summarize the fork's state. This summary is
   its signature. If the signature is new, take a checkpoint before the
   invariant check, because checking changes the state. In the bank, the
   check resumes suspended accounts and lets pending work finish before
   comparing the total balance.
4. If any fork violates the invariant, keep its starting checkpoint
   and commands for replay, then stop the search. Otherwise, add checkpoints
   for new signatures to the pool and start another round.

One round can suspend an account. A later round can start from that
checkpoint, queue a credit, and save another checkpoint. A third round can
try killing the account while that credit is still queued. The search
builds up a sequence across rounds, even when each fork tries only a few
commands.

Each fork gets a fresh range of transfer IDs so new transfers cannot reuse
an ID already recorded in the checkpoint. In fixed mode, the bank would
debit a new transfer with a reused ID and skip its credit as already applied.

## Simplifying the reproduction

When the CLI prints `Trying a shorter reproduction...`, it restores the
fork's starting checkpoint, removes a command, and tries the remaining
commands. It keeps the shorter sequence if it still violates the invariant.
For example, if a credit is already queued, the search might shorten
`wait → kill account 2 → wait` to just `kill account 2`.

For the bank, it also tries retiring idle accounts the remaining commands
never use. Retiring removes those accounts and moves their balances to a
retired total that still counts in the invariant check. This leaves fewer
account processes to run, and the state report shows the accounts named in
the replay commands.

In the [bank report](#reading-the-bank-report), only the kill remained
after dropping commands. The search then added the retirement command.
All 10 replays still found a violation, and the final state report shows
account 187.

A `repro` run executes the saved commands once and reports whether a
violation recurs. Guest processes can run in a different order on each
replay, so the same commands can produce different results.

## Cluster: replay a failover

The cluster example runs a primary-backup bank on three VMs with networking
disabled. All messages between the VMs pass through a host router, which
queues them and delivers them when the search asks. A cluster checkpoint
saves all three VMs and the router's state, including undelivered messages.
Forks start with the same node logs and the same messages waiting to be
delivered.

In bug mode, the primary acknowledges a transfer before the backups apply
it. A checkpoint can preserve the queued replication messages.

```text
Checkpoint: transfer acknowledged, replication messages queued
├── Restore → deliver replication → partition primary → fail over
│   The promoted backup has the transfer.
└── Restore → partition primary → fail over
    The promoted backup is missing the transfer.
```

The router drops messages when either endpoint is partitioned at delivery.
After healing the network and draining the queue, the check looks for
every acknowledged transfer in the primary's log. Fixed mode acknowledges
only after every backup has applied the transfer.

```sh
just fork-search cluster
just fork-search cluster --mode fixed
```

## Options and saved files

Options include `--mode bug|fixed` (default `bug`), `--seconds N` (default
180), `--workers N` (default 6), `--steps N` (default 3), `--no-corpus`
(fork only the starting checkpoint), `--seed N` (default 1), and
`--out OUT_DIR`.

The seed controls command selection within each fork. The order in which
parallel forks finish can change which checkpoints the search keeps.
`--help` prints usage. The command exits with status 2 for unknown commands
and options, missing arguments, invalid modes, or values below 1 for
`--seconds`, `--workers`, or `--steps`.

The search checks `--seconds` between rounds. A round in progress can finish
after the budget expires. A fork that runs longer than 10 minutes counts as
a crash. The search still reports violations found by other forks in the
same round. If every fork in a round crashes, the search stops with a crash
result.

Each search creates a private run directory inside `OUT_DIR`, which
defaults to the system temporary directory. Between rounds, it retains up
to 12 bank checkpoints or 6 cluster checkpoints. A round can write more
candidate archives before pruning them. If the search finds a violation, it
saves the reproduction in `failure/` inside the run directory.

Keep archives private because they contain guest memory. Use the same
runtime build to replay a saved failure. Replay only failure directories
you trust. They supply the system module, commands, and expected archive
digests.

A restore generation is a number reserved for one restore attempt. The
search uses each number once across all checkpoints descended from the
same original VM, so newly created references and unique integers stay
distinct across restored copies. Each replay reserves fresh generations in
`replay-generations/` inside the failure directory before starting its VMs.
Use one shared failure directory for concurrent replays. Keep
`replay-generations/` with the failure directory when moving it to another
host.

Each cluster node uses its own cache directory under
`~/.cache/kettlecorn-fork-search/` so images for different nodes don't evict
one another.

## Files

- [`guest/`](guest) contains the OTP applications. The example builds them
  with `Kettlecorn.Source.compile/2`. `lib/fork_search/bank.ex` and
  `cluster.ex` drive them through the `ForkSearch.System` callbacks.
- `lib/fork_search/search.ex` implements the search.
  `lib/fork_search/shrink.ex` simplifies the reproduction.
- `just test-fork-search` checks forks of bug-mode and fixed-mode checkpoints
  for both systems, cluster capture, generation reservation and CLI parsing,
  then runs a bank search and replays the saved failure.
