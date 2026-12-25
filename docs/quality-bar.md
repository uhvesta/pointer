# The bar: better than Cursor Tab

This is what "better than Cursor ever was" has to mean before anyone says it about pointer, where
pointer stands on each point, and how to check. Update it whenever a number changes.

**Nothing here shows that pointer beats Cursor yet.** The parts that need no model are measured.
How good the suggestions are depends on a live model, and that has not been measured.

## What Cursor has published

| Figure | Value | Source |
| --- | --- | --- |
| Server latency, median, first Tab model | 475 ms | [Jan 2025](https://cursor.com/blog/tab-update) |
| Server latency, median, Fusion | 260 ms | [Jan 2025](https://cursor.com/blog/tab-update) |
| Context, Fusion | 13,000 tokens | [Jan 2025](https://cursor.com/blog/tab-update) |
| Suggestions shown, after online training | 21% fewer | [Sep 2025](https://cursor.com/blog/tab-rl) |
| Accept rate, after online training | 28% higher (relative) | [Sep 2025](https://cursor.com/blog/tab-rl) |

Cursor has published no accept rate as a plain percentage, no accuracy on a public benchmark, no
figure for jumps, and no latency as the user sees it. Where the table below has a target for one of
these, it is pointer's own choice and not a Cursor number.

The closest published figures from others are Zed's for Zeta 2.1, an open model that pointer can run:
median 136 ms and 90th percentile 350 ms, with about 90 output tokens
([May 2026](https://zed.dev/blog/zeta2-1)).

## The bar

| | Target | Where it comes from | Pointer today | Check with |
| --- | --- | --- | --- | --- |
| 1. Model answers | 260 ms median | Cursor's published figure | **not measured** | `pointer-tune bench` |
| 2. Right suggestion on screen before the line is typed out | 90% of lines | our own | 100% simulated, was 0% | `tests/bench/typing.mjs` |
| 3. Edits exactly right | 60% | our own | **not measured** | `pointer-tune bench` |
| 4. Shown suggestions that are exactly right | 70% | our own | **not measured** | `pointer-tune bench` |
| 5. Next-edit jumps | all bench cases | our own | engine can deliver all 4; **live model not measured** | `pointer-tune bench` |
| 6. Quiet where nothing is wanted | all bench cases | our own | filters tested; **live model not measured** | `pointer-tune bench` |
| 7. Suggestions accepted in real use | 30% | our own (Cursor's example breaks even at 25%) | **not measured** | `pointer.stats`, `:PointerStats` |

Rows 1 and 3 to 6 need one run with a live model. Row 7, and a fair comparison with Cursor, need
someone to write code with both for a few days.

## The typing simulation

`tests/bench/typing.mjs` types 50 lines of TypeScript, Python, Rust and Go into the real `pointerd`,
one key every 130 ms (about 90 words a minute). The model is a stand-in that always knows the line,
but takes as long as a real one would. So this measures everything except the model's judgement, and
real savings will be lower.

"Before" is the version at commit `7c1c27b` with its own prompt format; "after" uses `edit_span`.

| Stand-in model | | Right suggestion in time, typing on | From stopping to type to the suggestion | Output tokens per line |
| --- | --- | --- | --- | --- |
| 160 ms to first token, 250 tokens/s | before | 0% | 989 ms | 153 |
| (about Cursor's 260 ms in all) | after | 100% | already there | 48 |
| 500 ms, 150 tokens/s | before | not run | 1,921 ms | 144 |
| (slow network) | after | 97% | 231 ms, on the few lines it missed | 37 |
| 100 ms, 60 tokens/s | before | not run | 3,142 ms | 180 |
| (small local GPU) | after | 100% | already there | 55 |

"From stopping" is the median wait of a user who types 12 characters of a line and then pauses.

Two things made the difference. Each key used to cancel the request made for the key before, so
nothing arrived until the typing stopped. And the model used to write out all of the 30 to 50
lines around the cursor again; now it writes only the line that changes.

Pointer's own work for one key, sending the text included, with a stand-in for the model (median, on
the Linux machine it was built on):

| Lines in the file | 500 | 5,000 | 20,000 |
| --- | --- | --- | --- |
| Take in the change | 1 ms | 7 ms | 35 ms |
| Get ready to ask, and check the answer | 1 ms | 4 ms | 14 ms |

## What the model gets to see

A model can't use a type or function that isn't in its prompt. `pointer-tune bench --context` builds
the prompt for 19 edits whose right answer depends on code elsewhere, on something turned down, or on
something just deleted, and looks for it there. No model takes part, and where a language server is
needed the case says what it would answer.

| | Prompts that hold it |
| --- | --- |
| `04a5db0` | 3 of the first 12 |
| `398bf87` | 12 of the first 12, 13 of 17 |
| `545ac2b` | 17 of 17 |
| now, in each of `edit_span`, `zeta2_1` and `fim` | 19 of 19 |

The cases were written for this work, so 19 of 19 says that these gaps are closed, not that none are
left. Whether a model then gives the right answer is row 3 above. The cases are in
`crates/pointer_tune/bench/context.txt`.

### On code that wasn't written for this

The same question for lines that people really added, taken from the last 20 to 25 releases of six
public libraries. Two fifths of the line are typed. Of the names in the rest that occur in the
project already, how many does the prompt hold? No language server takes part.

| | Names held | Lines with all of them |
| --- | --- | --- |
| anyhow, indexmap, ureq (Rust) | 160 of 175 | 79 of 93 |
| zod (TypeScript) | 44 of 46 | 17 of 19 |
| httpx, requests (Python) | 100 of 118 | 41 of 54 |

Most of what is missing belongs to the standard library (`is_empty`, `from __future__`) or is a word
in a text, and a model knows or writes those without help.

## Running the model benchmark

```sh
cargo build --release --workspace
export ANTHROPIC_API_KEY=...   # and/or OPENAI_API_KEY, GEMINI_API_KEY
./target/release/pointer-tune bench --backends claude-haiku,openai,gemini-flash --show
```

The first line of the result is what a model scores that never suggests anything: no edits, all of the
quiet cases, and all of the jumps, because pointer finds those by itself. Read a real score against it.

For a local model, start it first and name `zeta` instead (see the README). One run is 33 requests
of up to a few thousand tokens per backend. `--show` prints every answer that wasn't right, which is
the place to start when a number is low. The cases are in `crates/pointer_tune/bench/cases.txt`; add
one whenever pointer gets something wrong in real use.

To see how a model does on edits that people really made, point it at any git repository:

```sh
./target/release/pointer-tune bench --commits ~/some/project --backends claude-haiku --cases 100 --show
./target/release/pointer-tune bench --commits ~/some/project --context --show   # no model: names only
```

It sends parts of that project to the model, as Pointer does. A public project may have been in the
model's training data, so your own recent commits say more.

Imports of a file come after its other changes, since few people write those first. Until Dec 25,
2026 they came in the order of the lines, so scores from before then don't compare.

With a model that never suggests anything, only the places that Pointer finds by itself are left. On
539 changes from the six public libraries it used to offer 131 of them, and 25 needed a change. Now
it offers 109, and 56 do. Most of the gain comes from code that still reads the way the
user's did before they changed it, and from no longer taking a variable for something that other
files know. A commit doesn't show everything that was worth looking at, so the real share is higher.
These changes were looked at while working on it, so expect less elsewhere.

`pointer-tune eval` is older and answers a different question: its 12 cases are also written into
the test simulators, so 100% there says that the plumbing works and nothing about a model.

## Writing from the top down

Offering to create a file that is not needed is worse than offering nothing. So Pointer was run over
finished projects, where nothing is missing, as if every line had just been written: zod, anyhow,
ureq, httpx, requests, indexmap, npm, and `cmd/go`, `net` and `encoding` of Go. In 1,958 files it
found one thing to write that was there already. `finished_code.rs` checks the same for this
repository. Python packages without a list of dependencies are the weak spot: in the 1,181 files that
a Linux distribution puts in `dist-packages` there were 85, nearly all uses of a library that is not
installed.

A Go todo server was written like this once, with a recording of every key and answer. Tab reached 2
of its 4 missing pieces then, and 6 of the 15 places that it offered were wrong. Played again, the
recording leads to all 4 and to none of the wrong ones. The same server was then typed into VS Code
in a browser with a real `gopls` and `gofmt`, where plain Tab reached all 4 too. A server in TypeScript, with the language server that VS Code
brings along, got stuck between two files at first. Now Tab goes through its 3 files and back for the
method that the last one needs. The fixes were made while looking at these servers, so expect less
elsewhere.

The real editor test writes a `main.go`, and lets Tab create and draft the two files that it needs.
The model there is a stand-in, so this says nothing about how good a draft is.

### Code that was left out on purpose

Tab also leads to what stands in for code: `todo!()`, or a body with only a "not implemented" error or
a TODO comment in it. Unasked, only what the user wrote since they opened the file counts. In the last
119 commits of six public libraries, a TODO that was there already was touched in about 3 of 100 cases,
and none that was there shared a telling word with the message of the commit. So an old one is no sign
of what comes next, also when it seems to fit the goal. In 1,600 files of finished code there are 12 such
places in all, and none is offered unless someone asks.

## Going by what the user said

The goal comes first in every prompt, where it changes least, so models that keep the start of a
prompt still do. Without a goal the prompts are the same as before, to the letter.

`pointer-tune bench --goals` runs nine edits twice, without the goal and with it. In six the goal
settles what is right, such as a status code or a default that was decided. In two the place has no
part in the goal or is finished, and nothing should be shown. In one the work has moved on, and the
latest edit has to win. No real model has run them yet, so whether a goal helps is still open.

With `--commits <repo>` as well, every edit from that project's history runs twice too, the second time
with the commit's message as the goal. People write that once they are done, so it says more than a
goal would, and what it gains is the most that a goal can.

An answer that Pointer shows in several steps counts as right when the text is right after one of them,
and the report says for how many that took more than one `Tab`. Before suggestions came in steps, 40 of
88 answers that a large model had given to real edits were exactly right. The same answers, shown in
steps, are right 45 times with the first `Tab`. No model was asked again for that.

The real editor test sets a goal, and lets Tab write an empty `main.go` and then the file that it
needs. The model there is a stand-in, so this shows that the goal arrives, not what a model makes of
it.

The chat that works the goal out has run only against stand-ins: through the real extension in VS Code,
and through the Copilot bridge's protocol in Neovim. No Copilot account has been tried, and no real
model has shown whether it asks good questions.
