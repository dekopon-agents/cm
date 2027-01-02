# cm

`cm` is the command line of the cm API. It makes API calls through a client generated at build
time from the API's OpenAPI document, vendored as [`openapi/cm-api.json`](openapi/cm-api.json), so
a route the two sides disagree on does not compile, and an answer with a key the document does not
give is an error naming it. `cm --help` lists the commands. The API's address is `CM_API`, else
`api = "<url>"` in the user's `config.toml` (below). It must be `https://`: `http://` is taken only
to a loopback IP address, such as `http://127.0.0.1:8080`, and not to `localhost`, and such an
address is never reached through a proxy, whatever `HTTP_PROXY` or `ALL_PROXY` says. Tokens are
minted locally from an Ed25519 key (`cm key new`, `cm token mint`, `cm token renew`) and read
on every call from `<CM_TOKEN_DIR or ~/.config/cm/tokens>/<epoch>/`.
On every API call, cm checks `CLAUDE_CODE_SESSION_ID` and then `CODEX_THREAD_ID` and sends the
first value with 1 to 128 visible ASCII characters as `cm-session`, if it finds one.
The caller supplies the session ID shown by `cm events` and `cm card show`, so it proves nothing
about who made the call.

`cm upgrade` puts the release the API asks for in place of this binary, after checking its sha256
file. It reads only `min_client` from `/health`, so an API whose answer this binary cannot otherwise
read still names the release that can.

## Choosing API permissions

`cm token templates` lists the API's defaults, every single permission and the bindings
each requires. It runs offline without a key. On the machine with the authorized key,
mint a reader. Give its holder just `demo/@read.jwt` under their token folder.
The last command takes one API read and needs no key.

```sh
cm token templates
cm --epoch demo token mint --key signing.pem --template reader --for 1h
cm --epoch demo board
```

A slot selects a file. The API checks the signed permissions on each request. A service
slot uses `@<slot>.jwt`. A lane uses `<lane>.jwt`, even on a lane called `run`.

| Slot | Default template or single permission | Uses |
| --- | --- | --- |
| read | reader | Board, history, account lists and other reads |
| run | loop | Demand, starts, registration from main, daily archive, loop reports and admission |
| supervisor | supervisor | Operator service reports and admission |
| plan | editor | Hand creation, changes, landing clears and checks |
| admin | owner | Force, administration, connectors and capture |
| label | judge | Clobber judgments |
| operate | operator | Operator controls |
| adjudicate | adjudicator | Yield decisions |
| admit | quota:admit:epoch | Hand usage and draft check admission |
| `--lane NAME` | builder | Claims, worker starts, admission, reports, ship and gate work |

Use `--template` once per list or single action. The union is sorted and duplicates
across choices collapse. The first choice selects its default service slot unless you
give `--slot`. Use `--lane` instead for a lane-bound list. The actor defaults to the
slot or lane name, except that a lane called `run` uses `lane-run`. Keep `run` for
runner starts. Use `--sub` to name another actor.
The epoch selects the folder even for unbound reads. Only required bindings are signed.

For a board-only reader, save this as `local.toml`. Every definition is checked at once.
Use distinct names and nonempty arrays of unique known scopes. Defaults cannot be replaced.

```toml
[templates]
desk = ["board:read:all"]
```

Mint into the holder's own folder. Each mint atomically replaces that slot, mode 0600,
and prints the path. The second example lets a person inspect demand for one epoch.

```sh
cm --epoch demo token mint --key signing.pem --templates local.toml --template desk --slot read --for 1h
cm --epoch demo token mint --key signing.pem --template demand:read:epoch --slot run --sub sky --for 10m
cm --epoch demo demand
cm --epoch demo token mint --key signing.pem --template quota:admit:epoch --for 1h
cm --epoch demo token mint --key signing.pem --template builder --lane test --for 24h
```

Only `read`, `run`, `supervisor` and eligible lane files renew. Renewal verifies
the signature, bindings and exact current default list for the slot. Within six hours
of expiry, including expired files, it keeps the actor and permissions for another
24 hours. Use `cm --epoch demo token renew --key signing.pem --lanes lanes.toml` to
include eligible lanes. Omit the table for services only. A changed list stays as
issued. The loop logs differences and `cm watch` reports them as `remint`. Check the
missing and extra permissions in the warning, then remint before
expiry. Remint custom lists and human grants by hand. Keep signing keys with the issuer
and the loop. Agents reread their files as they work.

### Pairing releases

Stage the client first for paired testing. Hold automatic adoption until the matching
API is live and `cm api check` passes. It requires the same numeric `x-cm-grants.format`
as the vendored document, also checked on refresh and deployment. Replace earlier grants
and reissue connectors at cutover. The old `scope` claim is refused. For format 1,
a demand claim body looks like
`{"sub":"sky","exp":2000000000,"scopes":["demand:read:epoch"],"epoch":"demo"}`.
Template names exist only at mint time.

### Connectors

A connector is one revocable secret for a hosted client. With the admin
token, `cm connector add <name> --for 365d` makes one and writes the secret the API hands back
once to `<token folder>/connectors/<name>.secret`, mode 0600 in a folder it sets to 0700. It never
prints the secret and never writes over a file already there. `cm connector revoke <name> --reason
<text>` revokes it and, once the API confirms the revocation, deletes that file; `cm connector
list` shows each connector's permissions, lifetime and revocation.
The default list is `chat`. For board access alone add `--template mcp:use --template board:read:all`.
For control choose `--template chat_control` explicitly. The API checks delegation.
For example, `PUT /v1/connectors/desk` can carry
`{"ends":2000000000,"scopes":["board:read:all","mcp:use"]}`.
`cm token renew` leaves `connectors/` alone.

The epoch comes from `--epoch`, then `CM_EPOCH`, then `epoch` in the user's
`~/.config/cm/config.toml` (or `$XDG_CONFIG_HOME/cm/config.toml`). Worktree reports use
the epoch recorded with the claim when `--epoch` is omitted.

The 0.19 line, which wrote campaign folders on disk, stays at the tag `cm-0.19.0` and its release.
The Homebrew tap follows the newest release.
`main` merges through a merge queue.

## A subscription login for the API

The API reads each subscription's usage with a login of its own, never the one the `claude` or
`codex` CLI uses. `cm auth login <account>` makes that login in cm's own process, checks it and
stores it in 1Password. It needs no token and no API, and starts no vendor program. Run it
yourself in a terminal. It refuses without one on stdin and stderr.

If you have multiple 1Password accounts, set `OP_ACCOUNT` to the account that holds the `cm-api`
vault before starting cm. For example, run `export OP_ACCOUNT=example.1password.com` in the same
terminal. The `<account>` argument selects the subscription. To store the login, cm sends the
whole item to `op item edit` on stdin, so `op` cannot read an account choice there.

```sh
cm auth login claude:example --no-store
cm auth login claude:example
cm auth login codex
```

For `claude:<profile>`, open the address cm prints and paste back the code. The login asks for
the scope `user:profile` alone. For `codex`, enter the code cm prints on the page it names. cm
then checks, in this order:

1. Scopes (Claude): the vendor granted exactly what was asked.
2. Identity: the login is in the organisation the account's own CLI is logged in to, read from
   `~/.claude-<profile>/.claude.json` or `~/.codex/auth.json`.
3. Usage: one read, with the User-Agent the API sends, answers with a five-hour or a weekly
   window. cm prints the windows' names and no numbers.
4. Denial (Claude): a one-token model request is refused with 401 or 403.

The first check that fails is named, the login is dropped and cm exits non-zero. No token,
organisation id or account id is printed.

`--no-store` starts no `op` and drops the login at the end. It reads usage six times, ten
seconds apart, and fails if any read is rate limited.

Otherwise cm starts `op item edit cm-api-login-<name> --vault cm-api` once, which asks for one
Touch ID, with the whole item as JSON on its stdin. In the name `:` becomes `-`, so
`claude:example` is `cm-api-login-claude-example`. The item, a Secure Note whose concealed field
`credential` holds the login, must already exist. cm keeps no copy. It prints the first 8 hex
digits of the stored document's SHA-256 and the reload command to run next. The reload's answer
shows the same digits once the API holds the login.

## Subscription accounts and their reserves

The API keeps each subscription's usage, and a reserve for each usage window: the percent kept
back from cm's own work. Use the admin token to register an account with `cm quota account add`
and change its place or reserves with `cm quota set`.

```sh
cm quota account add claude:example --provider anthropic-subscription \
  --reserve five-hour=5 --reserve weekly=20 --reason "keep a fifth of the week"
cm quota account add codex --provider openai-chatgpt-subscription --reason "a new subscription"
cm quota set claude:example --first --until reset --reason "finish the batch"
```

`--reserve` takes `five-hour` or `weekly`, each at most once, and a percent from 0 to 100. A window
you don't name keeps its reserve. A new account starts with 0 for five hours, and for the week
with 10 (Claude) or 5 (Codex). The order and reserves apply across all cm starts for that provider.

`--first`, `--last` and reserves stand until changed unless you give `--until` or `--past-full`.
Use `--until reset` for the weekly reset or give an RFC 3339 time. A new temporary setting
replaces the previous one. Use `--until now` alone with the account and reason to end it.
`--past-full` can spend money beyond the subscription and requires the owner's word for that
login. It expires with any accompanying changes at the weekly reset by default. It never lifts
the five-hour limit.

To keep a login idle, set `--reserve five-hour=100 --reserve weekly=100`. Each reserve applies
only when its window is reported. Check that both are in force and no `--past-full` is active
with `cm quota account list`, since temporary settings can override standing reserves.

With the read token, `cm quota account list` shows accounts in API order, including each one's
place within its provider, effective reserves, temporary setting, signed-out machines and latest
reading. For Claude logins, it shows paid credit when reported. Only amounts reported in US
cents appear as dollars. Credit can be older than the percentages, in which case it shows
its own read time. The command asks no vendor for a new reading.

```
claude:example (anthropic-subscription): login live; place 1; reserve five-hour 5%, weekly 20%
  temporary until 2026-01-07T09:00:00Z; first; past-full off; finish the batch
  read 3m ago, at 2026-01-02 03:04 UTC
  five-hour 12.5% used, resets 2026-01-02 06:00 UTC
  weekly 40% used, resets 2026-01-07 09:00 UTC
  credit $12.40 of $1,000.00 used
codex (openai-chatgpt-subscription): login vault_unreachable (pending); place 1; reserve five-hour 0%, weekly 5%
  no temporary setting
  no usage reading
```

`--json` prints the API's answer with `reading_age_seconds` added to each account that has a
reading.

After `cm auth login` stores a login, or after you empty its item to take the login away, have the
API read it again with the admin token:

```sh
cm quota credential reload claude:example --reason "a new login"
```

It prints the login's state, a cause when the API gives one, and the first 8 hex digits of the
SHA-256 of the login the API read, or that it read none. Any state is an answer, so cm exits zero.
cm waits two minutes and sends the reload once. If no answer comes, the reload may still have gone
on: `cm quota account list` shows the state it left.

## Ideas

`cm idea register --at <commit> <file>...` reads the files at a commit on `origin/main` with
each idea's `id` from the TOML header between `+++` lines. It checks for cycles before sending
anything, then uses the plan token to register each idea after its `depends_on` and `into`
targets in the batch. If the API refuses a file, cm stops and names the ideas already registered.
For one file, `--file <file>` still works. An explicit `--idea <id>` must match the header.

With the read token, `cm idea list` shows each idea's maturity, title and live card count across
epochs. Use `--maturity build --without-live-card` to find build ideas with no planned, working
or submitted card. `--json` keeps the API response shape. `cm idea show <id>` includes every
revision and card. `cm idea standing` prints a Markdown page with links relative to the idea
files. It names ideas without a checked header on stderr and omits them from the page.

## Studies

Run these examples in the planning checkout. List and show can use the current
checkout. To file or withdraw a request, name the planning table with `--lanes FILE`
or set `lanes` in `config.toml`. A table in the current project alone cannot select
where to push a private request.

```sh
cm study register --at HEAD studies/latency.md
cm study list
cm study show latency
cm study again latency --lanes lanes.toml --after faster-cache --reason "Measure the new cache"
```

Register reads one or more files on origin/main with the plan token. Put the question
and its settings in the TOML header and explain how to repeat the measurement below it.

```toml
+++
id = "latency"
asks = "How long does a warm lookup take?"
steers = ["lane lookup: effort"]
rests_on = ["rule/cache"]
answered = 2026-03-15
answer = "A warm lookup takes six seconds."
changes = "Keep the cache below seven seconds. Otherwise test a smaller index."
enough = { lane = "lookup", runs = 40 }
+++
```

List and show use the read token. Show includes every revision and the saved and current
values. List puts aged answers first, highest `share` first in each group. A changed
setting, a passed due date or a missing answer qualifies. So does a rule with at least
10% new words at its current commit. cm matches word occurrences against the kept
commit, using each commit's `[files]` paths or a unique `<rule-id>.md` without a table.
For each steered or sampled lane, cm compares mean cost per run for the same model
from the answer onward against the preceding two days. Use bare TOML dates or
timestamps for `answered` and `due`. Times without offsets use UTC. A date alone
starts the sample at midnight UTC and stays due through that day. A factor of 1.4
either way counts with at least eight priced runs on each side. Missing evidence
is marked unavailable. When applying a table, cm warns only about settings changing
from the last applied table. A failed comparison leaves the apply to the API.

Again requires a valid lane table at a path without symlinks and one shared
origin URL for fetch and push, without inline credentials.
It pushes to planning main. Without `enough`, it uses read and plan to file the
brief immediately, carrying each `--after` as a dependency. With `enough`, it uses
read and saves one pending request per study and epoch under `store/factory/study-wishes/`.
See the wait in `cm study list` and withdraw with `cm study again latency --lanes lanes.toml --drop`.
The standing loop counts completed runs after the last shipment, or after the request
when there are no dependencies. An archived shipment counts. Cancellation or an
unknown shipment time blocks the request. A request keeps its original run count
and sampling lane. A history read stops after 1,024 pages and reports incomplete
evidence as unavailable.

After a lost reply, retry with the same study, dependencies in the same order and
reason. Within the epoch this identifies the same request, even after the loop
has published its brief. Give a new reason to request a separate measurement.

The loop needs Git push access. It replaces ready requests with briefs on main for
the ordinary scanner, using read and run. At most two loop-filed briefs wait to start.
At registration the API attaches the study revision it pins to the worker's packet.
Both kinds of brief use that copy for the question, last answer, instructions and
decisions. Each asks a researcher to land the next answer in the study file.

## Check a draft's promises offline

`cm card promises` checks a writer's JSON declaration against a local draft. It prints the
checked declaration as JSON, preserving promise order and wording. It needs no configuration,
token, Git checkout or model. It writes neither file and registers nothing. Preflight and
card creation do not require a declaration.

Try this pair in an empty directory. The digest includes the final newline.

```sh
printf 'Print the total in cents.\n' > draft.md
cat > promises.json <<'EOF'
{
  "version": 1,
  "card_sha256": "51dcbc30b805843d496fb042f99a832fb11377f23ee15d575d7d6f77770606c8",
  "ambition": "Show the exact amount due.",
  "source": "unknown",
  "promises": [
    {"id": "sum", "statement": "Add the items.", "verification": "2 and 3 give 5."},
    {"id": "unit", "statement": "Report cents.", "verification": "unknown"}
  ]
}
EOF
cm card promises --file draft.md --declaration promises.json
```

Version 1 requires exactly the fields shown and at least one promise. Use nonblank strings
and distinct ids. Write `"unknown"` for a gap in ambition, source or verification. Each
statement must say what is promised. cm checks the structure and the lowercase SHA-256 of
the exact draft bytes. It does not judge the claims. After an edit, review the promises
and update the digest. On failure, cm names the problem on stderr and exits nonzero.

## Archiving finished cards

With the plan token, archive shipped or cancelled work cards and lane bugs by name
or age. Their gates and bugs go with them. Archiving moves no files and leaves
shipped dependencies satisfied.

```sh
cm card archive one two --reason "finished together"
cm card archive --ended-before 7d --reason "finished more than a week ago"
cm board --archived
cm card unarchive one --reason "keep visible"
```

Give up to 500 names per command. By age, cm fixes the cutoff once and archives
up to 500 cards per request, oldest first. It skips parked cards, cards brought
back and cards with live gates or bugs. If a request fails, cm counts only
confirmed changes. Run the same command again to finish the rest.

With the read token, `cm board --archived` adds the newest 50 finished cards
after the live board. Add `--all` for every page. With `--json`, `board` holds
the live board, `ended` the finished rows and `left_out` the number still unread.
`cm card show --card one` says who archived the card and why.

## Find unfiled drafts

From the planning checkout, `cm card drafts` lists the last ten days of additions
to local HEAD, newest first. It reads the selected epoch’s headers in design
Markdown matching the Git pathspec `store/designs/*cards*.md`. A factory file
awaiting registration takes precedence over a design with the same id.
Check `cm board` for reported registration failures. The list implies no approval.

```sh
cm card drafts
cm card drafts --days 40 --settlements decisions.txt
cm card drafts --all --settlements decisions.txt --include-settled
```

For each design you set aside, copy the id and Git blob id from the output
into a local text file and add a reason or successor on the same line.

```text
wider-table 0123456789abcdef0123456789abcdef01234567 replaced by table-layout
```

Leave waiting drafts out of the file. A change anywhere in a file brings its
drafts back. Settlements never hide factory files.

Each visit uses the read token once. The first reads the event history. Later
visits ask for changes, including when the board is empty. A restore can replace
the history. Only taken ids and the cursor persist in private local state for
that API and epoch.

## Queue cards from main

Land a card as `store/factory/cards/<epoch>/<card>.md` on the planning repository's
main branch. The writer needs no cm token. Each standing loop pass fetches main through
the lane table's checkout and looks for new files in that directory. This header sends
`demo/topic.md` to the study lane when it lists `example/tools`.

```toml
+++
name = "cmrn:demo:card/topic"
title = "Measure retry delays"
classes = ["change"]
repo = "example/tools"
relies_on = []
kind = "study"
+++
```

The loop and `cm card create --file cards/topic.md` choose the same way. The command
reads the configured lane table when needed and prints the lane it chose.

- For `study`, `eval` or `design`, the study lane must list the repository in `repos`.
- For `build`, exactly one model lane besides study and rules must list it.
- Without `kind`, exactly one model lane must list it, counting study and rules too.

A header `lane` or `--lane` overrides that choice. If you give both they must agree.
Use `lane = "rules"` for instruction changes or `lane = "mac"` for a person to take.
`cm board`, `cm why` and `cm card check` show the kind when present (`promise` in JSON).

For another try at earlier work, add `follows = "previous"` with the earlier card's local id.
After [two failed builds](#when-a-card-line-stops), the loop reports the stop on the board
and files a question for the owner if none is waiting.

The loop checks the epoch's history with read access and sends only the card id and lane
with run access. The API reads main and the file itself, two GitHub reads per registration
plus an App login when needed. It admits a name once, even across restarts and concurrent
loops. Cancellation leaves the name taken. Use `cm card repin --behind` for later edits.
`cm board` lists each file that could not be registered and why (`unregistered` in JSON).
A complete pass replaces that list and retries files still on main.
When several cards land together, the loop tries their dependencies and predecessors first.

Let `cm child`, `cm card move` and `cm card create` publish their own files. Their commits
carry the trailer `Cm-Registration: explicit` so the loop leaves those files to the command
even if it stops between push and registration. Retry that command to finish.

If you push a file yourself for `cm card create --at`, `cm child --at` or
`cm decide replace --at`, mark the first commit and every correction before pushing.
Otherwise the loop can take the name before it learns the command's lane, predecessor
or front position. Keep cards for automatic registration in a separate commit.

```sh
git add -- "$file"
git commit --trailer 'Cm-Registration: explicit' -m 'Add replacement' -- "$file"
git push origin HEAD:main
```

The loop also leaves a file with `replaces = ["topic", "other"]` in its header for
`cm card create --replaces topic --replaces other`.

Before the first run, give the API read access to planning main. Review **all** unregistered
files for the epoch, move drafts out of the directory and record what was removed. There is
no age cutoff.

## Moving planned cards

`cm health` lists the open epochs. Run `cm card move` on `main` in the card files'
checkout. Set `CM_CARDS_DIR` to the folder containing `<epoch>/<id>.md`. It defaults
to `cards/` if that directory exists, otherwise the current directory.

```sh
cm --epoch rain card move --to sun --reason "finish together" --lane green=blue one two
```

Include all live work cards connected by waits in either direction. cm names missing
cards before writing. It keeps each lane unless you map it with `--lane old=new`.
The command needs read and plan tokens, with admin in place of plan if a selected
card has a prior submission.

cm reads the pinned files, rewrites their names and `relies_on` from live waits
(including replacements), pushes one commit to main, then sends one move. If the
API refuses `move_stale`, run the command again. cm reads the new pins and can
replace its earlier output in a new commit. Local edits to the destination files
stop the move. `cm card show` gives the other name on each side of a move.

Use `--to limbo` to park the cards without writing files. `cm limbo list` shows
arrivals in order, including entries that have since moved on. Add `--archived`
to include archived cards. To restore parked cards, give the old names from
that list. A move checks dependencies in both directions, including archived entries.

```sh
cm card move --from limbo --to sun --reason "ready" cmrn:rain:card/one cmrn:rain:card/two
```

## Replacing planned cards

To join or redo planned cards, write the whole new card and register it in their place:

```sh
cm card create --lane build --file cards/both.md \
  --replaces topic --replaces other --reason "one change does both"
```

```text
both is registered on build, number 2 in line
it replaced topic, whose file was at 1111111111111111111111111111111111111111
it replaced other, whose file was at 2222222222222222222222222222222222222222
now waiting on both: later
```

It is one write or none, so no agent can claim an old card in between. The new card starts again
at preflight, even if `cm card check` accepted its draft, and takes the place in line of the
earliest card it replaces. The old cards keep their files and history, and `cm card show` names
the other side from either card. Each named card must be waiting, never claimed, with no bug card
on it, and in the new card's repository. The command needs the plan and read tokens.
Use `--follows` or the header's `follows` to join an existing line.

cm reads the named cards before it pushes anything, and stops there if an agent has one. If the
API refuses, no card changed, but the new file is on origin's main, and cm prints the commit. Run
the same command again to register the file as it is, or after a lost reply: the new card is
registered once.

## Preparing a subagent

`cm subagent` prints the quoted preamble from the accepted `worker` rule. Each call uses the
epoch's read token for one preview, so a launcher needs no checkout or local copy of the rule.
Use `--claude` for a single `helper` definition or `--json` for a quoted string. See
`cm subagent --help` for both launch commands. If the read fails or the rule lacks a single
nonempty quote block, cm exits nonzero, explains why on stderr and leaves stdout empty.

## Changing an epoch's lanes

Edit the epoch's lane table or a template, rule or skill it names, and look at what its agents
would be handed before you publish it:

```sh
cm --epoch demo epoch preview epochs/demo.toml --lane build --file cards/demo/card-9.md
```

cm reads the table, the files it names and the card from the disk, committed or not, and writes
nothing. A file the table names must be inside the table's checkout, by its own path. With the read token it follows that one card down that one lane and prints a line for each
claim: the lane, the card, its kind, and the packet's size in bytes or `no packet`. `--json` has the
packet texts. The card's `relies_on` must be empty.

Then merge the table to `origin/main`, pull, and apply it:

```sh
cm --epoch demo epoch apply epochs/demo.toml
```

cm reads the table at `HEAD` and sends nothing unless `origin/main` holds the same table now, so
an old checkout can't drop a lane added since. Write why the table changes in the commit subject.
The API requires a reason to start or change a table. cm uses the subject and full ID of the
published commit that last changed that file, or just the ID if the subject is empty. Later
commits to other files leave the reason unchanged. Each changed table costs one snapshot.

Before it sends the table to a running epoch, cm prints each lane the table adds or drops on
standard error:

```text
cm: the table adds lane lane-c
cm: the table drops lane lane-b
```

The comparison uses the read token. Without one, or when the read fails, cm says it can't compare
and sends the table all the same. The API refuses to drop a lane that still holds live cards
(`lane_holds_cards`): move its planned cards with `cm card edit --lane` and let the others finish.
A dropped lane's name can't be used again in that epoch (`lane_was_dropped`).

## Why a card changed

`cm card repin`, `cm card edit --lane` and `cm restore` need `--reason`, one line that stays in
the history. A swap, a model and `cm card first` take none, and `cm card repin --behind` writes
its own.

```sh
cm card edit --card card-9 --lane build --reason "it needs the build lane's model"
cm card repin --card card-9 --file cards/card-9.md --at HEAD --reason "acceptance 2 named a file that moved"
```

`cm card edit --card <card> --model <name>` changes which of its lane's models a waiting card names,
and `--model default` takes the name off. It needs the admin token, and a re-pin puts back the model
the card's file names.

After pushing corrected card files, one command re-pins every planned work card whose file on
`origin/main` differs from its pin:

```sh
cm --epoch demo card repin --behind --cards cards
```

`--cards`, or `CM_CARDS_DIR`, is the folder holding `<epoch>/<card>.md` in a local checkout. cm
fetches that checkout's `origin/main` once and looks in every epoch folder main holds, using the
read and plan tokens of `--epoch`. It prints one line for each card it re-pins and each it leaves
alone, and nothing for a card already at main's text:

```text
repinned demo:card-9 <old commit> -> <new commit> (changed at <commit>)
demo:card-7: file moved on main while working; re-pinned when planned again
demo:card-5: file gone from main
notes: the API knows no such epoch
demo:card-3: not re-pinned: refused not_planned: <the API's sentence>
```

A card someone re-pinned after the fetch, to a newer commit, is left alone and named. A refusal
doesn't stop the others, but cm then exits non-zero, as it does when it can't read main or the
API. Running it again is safe. A re-pin cancels the card's preflight, starts a new one and drops
the accepts it had, so `--dry-run` prints the same lines and sends nothing. The reason names the
commit that changed the file, unless you give `--reason`.

`cm card show --card <card>` prints each write that changed the card, oldest first: when, who,
the states on each side, the counters it moved and why. Then it prints each lane the card went
down and why. The heading names the event the record starts from. Earlier writes are only in
the `history` that `--json` prints. With `--line` it prints
[the card's line](#when-a-card-line-stops) instead. From a longer list:

```text
transitions, recorded from event 2 (earlier writes are only in the history):
2026-12-01 09:05 UTC review verdict by card-9~review~1: submitted → planned, rounds 0→1: review fix (card-9~review~1) [edges] An empty list panics.
2026-12-01 10:40 UTC ship verdict by card-9~ship~2: submitted → shipped: ship accept (card-9~ship~2)
lanes:
2026-12-01 08:00 UTC plan docs: create
2026-12-01 08:10 UTC plan build: it needs the build lane's model
```

### Wait for one work card

`cm card wait --card sample` uses the epoch's read token to read that card immediately
and every 60 seconds. It prints one line with `card`, `outcome` and `reason`, or one
object with `--json`. Use the exit status in a script.

- **0 shipped** — the work itself shipped, even if it has since been archived.
- **3 returned** — a completed stage sent it back for repair or merge. A return still
  awaiting a claim counts on the first read. Later reads catch new returns even if a
  builder has already reclaimed the card.
- **4 stopped** — the work was cancelled, parked or blocked by its own bug on disputes.
  The command names a replacement without following it.

A current shipment or stop takes precedence over a return. A park lifted between reads
can go unseen. An error, including a change of epoch lineage, exits 1. Usage errors exit 2.

## What a card still needs

With read and plan access, hold a work card with a note. `cm card show`, `cm board`,
`cm queue` and `cm why` show who parked it and why. Unparking also clears a builder's
wait. Dependencies and other holds still apply.

```sh
cm park card-9 --note "Wait for the maintenance window"
cm unpark card-9
```

`cm why <card> [--epoch <epoch>] [--lanes <file>] [--json]` follows the card's waits, including
dependencies and preflight. Each card names its waits. Shared dependencies are
expanded once, indented under the first card that needs them. A suffix like
`~pre~1` continues the parent card's name. Text shows the count and first three
claimable cards ahead in queue order. JSON keeps every name and the full IDs.

Each step lists every UTC date and whether the API says it is met, even when
a dependency comes first. JSON keeps the `after` and `met` pairs in `outside`.
The API checks dates at claim time. An operator with read and plan access can
change them by re-pinning the work card with `cm card repin`.

For a release or live wait, each step shows the target, the API's effective
answer and the loop's last reading, including its age and any blocker. In JSON,
`outside` keeps the evidence and `release_waits` adds age and advice by key.
When the queue includes `loop_report`, the step also shows whether the loop
reported the lane closed at that pass time. A lane can have claimable cards
while its ceiling is zero. The report can be stale and never changes claimability.

The current submission includes accepted gates that have left the board, even
after an owner continues a submission or gives a verdict. When a completed stage
uses an earlier approval, the work card shows a line like
`peer approval kept from submission 1 for submission 2`. In JSON, the work step lists
`{"gate":"peer","submission":2,"accepted":1}` in `skipped_reviews`.

Later stages come from the local lane table. `--lanes` overrides the path in
`config.toml`, which defaults to `lanes.toml` beside it. In the local plan, `+`
groups parallel gates and `->` marks the next stage. Missing or conflicting
plans leave later stages unknown.
A merge's later gates aren't worked out here.

A builder does a work card. A reader handles preflight, review or adjudication.
On `study` and `eval`, a researcher does the work. When a card waits for an agent,
`cm why` names the role and the lane.

A decision's `cm moves` or a `cm card first --dry-run` preview takes priority
over waiting. The preview requires earlier claimable, planned work on the same
lane. During a local whole-epoch motorcade, each card must be a named card or
a confirmed descendant of one. The count and order still come from the API.

When waiting for an agent, cm tries `/health` once for the age of the last demand read.
Even a manual `cm demand` updates that age. Only the operator can tell you
whether the loop is stopped. JSON reports `demand` as `{"seconds_ago":300}`,
`"never"` or `"unavailable"`, and `null` when no lookup was needed.

A shipped or cancelled card needs no next action. JSON gives the same ordered
`steps`, `local_plan` and `next`. If the reads disagree, cm reads again once.
A second disagreement reports the card as changing and leaves `next` null.
All requests are GETs and only the read token is needed.

## Manual work

`cm work --lane <name>` starts a launch with the lane's work token and claims its head. Use a
runner lane table and settings file. Place them beside `config.toml` as `lanes.toml` and
`settings.toml`, set `lanes` and `settings` paths in `config.toml`, or pass `--lanes` and
`--settings`. Relative config paths start at the config directory.

The worktree defaults to `trees.noindex/<lane>/<launch>` beside the settings file. For a missing folder, including one named by
`--worktree`, cm claims first, then clones the claim's repository as [described below](#runner).
An adopting lane requires a matching direct grant on fetched `origin/main` before its work
harness starts. With `cm work` or `cm claim`, `--card A` takes A or a gate, bug or child card
under it in or out of turn. On a lane whose kit lists [several engines](#runner), `cm work --card A`
reads A first and runs the engine A names. Without `--card` it runs the lane's first engine, and
a head card that names another goes back with a message naming the card to give:

```sh
cm --epoch demo work --lane build --card A
```

If any of the lane's engines has no command in the settings, `cm work` names its harness
and starts nothing. A command given after `--` still runs.

`cm work` needs Git 2.46 or newer, which a pull-request card's push relies on. With an older one
it ends before it records a start or claims, and so do `cm run --loop` and `cm motorcade`.

To retry a recorded launch, use the command printed when cm began
recording the start.

A new launch runs the lane's configured harness and requires a kit. Whenever cm chooses
the command, including on `--launch <id>` without a command, it resolves the harness
from the current files. Just before the first start or claim request, cm lists accounts
with read and uses the lane token to ask the API for a login in [provider-wide order](#runner). Retries of that
request keep the launch and its authorization. A new job on another login starts from scratch.

To supply your own command, use `--launch <id> -- <command>` with a recorded launch.
This also works on a lane without a kit. When running `codex` or `claude` directly,
cm asks for admission on just that account before claiming. It matches the executable's
file name ignoring ASCII case, including when you give a path. For `claude`,
set `CLAUDE_CONFIG_DIR` to an existing `~/.claude-<profile>` directory. Without that
profile, cm refuses the launch. Other programs run without a gauge check.

If a claim supplies no base and cm needs to create a branch, it starts that branch at
the fetched tip of `origin/main`.

Harnesses read the packet from stdin. For a pull request review, cm appends the change
at the head under review. From the second claim on, a builder with an open pull request
also gets the change, at the commit the forge reports even if the checkout has local commits.
First builds, direct work and merges are unchanged.

The diff against `origin/main` as fetched for the claim comes first, then whole,
line-numbered files at the named head. Under the same 120,000-byte limit as `cm review`,
cm lists any files it left out. If cm cannot build that text, for example because the
diff alone is over the limit, the harness runs on the packet alone and one line on
stderr says why. `.cm/packet.md` never holds the addition.

For a `codex exec` command without an explicit last-message option, cm sets
`--output-last-message .cm/result.json` and supplies `.cm/result.schema.json` if the command
does not already specify a schema. An explicit last-message option or a wrapper can continue
to arrange for the result to appear in `.cm/result.json`.

On a work branch, use a wait for a fact and an ask for a decision. A wait names
one release with `live` or `released` and an optional `version`, or a UTC timestamp
with `after`. Give the next builder a note. For example, a wrapper can write

```json
{"until":{"released":"lib","version":"1.2.3"},"note":"Run the compatibility tests."}
```

cm pushes the branch without opening a pull request and releases the claim with its usage.
The first wait costs no attempt. Each later wait spends an attempt. All waits count
toward the loop’s hourly ceiling. A failed push gives back the claim with the error.
If the API refuses the wait, cm asks with the refusal. Before sending the wait or the
resulting ask, cm saves it in `.cm/unsent.json` so a restart can send the same report.

Preflight, review and ship harnesses must include `blocked` alongside `verdict` and
`findings`. Set it to `null` if you checked anything. If you could check nothing,
set it to a string explaining why. cm then ignores the verdict and findings and
releases the claim with its usage. This spends neither an attempt nor a round.

For review and preflight, cm also gives the claim back this way if the harness's events
show no command ran. A nonzero exit counts, including a failed test or a missing file.
A request to run a command, a refusal or a failure to start it does not count. cm requests
`--json` for `codex exec` and `--output-format stream-json --verbose` for Claude.
Wrappers must pass the events through on standard output. The release reason names the
harness and the kind of error. Check the launch log for the full diagnostic, which can
include the command and its arguments.

### One card after another

A machine that wakes by the clock takes what the lane has and goes away again:

```sh
cm work --lane build --until-dry --cards 3 --for 2h
```

`--until-dry` does what `cm work` does, one card after another. Each card gets its own launch,
clone and agent. cm rereads the lane table and settings and asks for admission on each
card, reusing local gauge readings for up to five minutes. The clones stay, as `cm work` leaves them. It exits 0 when the lane has nothing to claim, is full or is paused. With `--cards N` it
also ends after N cards, and with `--for` once that long has passed when it would start another
card. It never cuts off a card under way. It takes no `--launch`, `--card`, `--worktree`,
`--resend` or command of your own.

Standard output gets one line a card as it ends, with what it reported and the whole minutes it
took, then one line saying why the run ended. With `--json` each is one object. Everything else,
the agent's own output included, goes to standard error.

```
card-1: submission, 24 min
card-2: given back, 3 min: the builder's command failed: exit status: 1, and the builder left no result in .cm/result.json: No such file or directory (os error 2)
card-3: ask, 11 min
build is empty: no card on it can be claimed now
```

Two claims in a row that are given back end the run with an error that names both cards, their
launches and the reasons: something is wrong with the machine, not with the cards. A submission, a
verdict, a bug card's result, a wait or an ask in between starts that count again. What ends a plain
`cm work` before its claim, such as an account at its reserve, ends the run with the same error,
and so does a report kept unsent.

The API refuses a claim on a paused lane as it does on an empty one. cm uses `read` to check the board. If that
read fails, cm says the lane may be empty, waiting or paused and exits 0.

A start that finds nothing never pauses the lane: [the runner](#runner) counts only its own.

## Standalone reviews

Use `cm review` to check a pull request or a commit range without claiming work.
Supply a local brief and a fresh output directory for each run.

```sh
cm review --repo owner/project --pull 42 --brief brief.md --out first
cm review --repo owner/project --range main~2..main --brief brief.md --out range
cm review --repo owner/project --pull 42 --brief brief.md --out second \
  --round 2 --prev-head "$(jq -r .head first/receipt.json)" --findings first/result.json
```

The command reads the same epoch, lane table and runner settings as manual work.
Use `--lane` to select a model kit (default `review-gpt`), or `--lanes` and
`--settings` to select the files. After cloning, just before running the reader, cm
lists accounts with read and asks for admission with the selected lane's token.
cm clones the repository from the same address the runner uses. Pull requests need
`gh` to read the base and head commits.

The reader runs in a temporary detached clone with the same harness command as on its
lane, [permissions](#what-agents-may-do) included, so it can build and test there. cm sets
only where the result goes. `codex exec` gets `--output-last-message`, `--output-schema` and
`--json`, in place of its own, also behind a program that passes them on, such as `env codex exec`.
A script that writes the command itself gets no option: cm reads the answer from `.cm/result.json`
or, if the script leaves none, from the last message in Codex's `--json` output. Claude's output format is `json` unless the
line asks for `stream-json`. A reader that moves HEAD or changes a file Git tracks fails the
review. The packet includes the brief, the diff and whole numbered
files at the head under a 120,000-byte limit for the diff and files together.
Files that do not fit are listed. An empty, oversized or non-text diff stops
the review. Rounds above one need the previous full head and findings, and
show the diff since that head first.

`result.json` holds the gate verdict, findings and a null `blocked` field.
`receipt.json` identifies the repository, pull request or resolved range, base,
head, round and the exact record appended to local spend. A successful command
can report either `ACCEPT` or `FIX REQUIRED`. For a merge, require `ACCEPT`,
`gating: true`, the intended repository and the exact current head. A blocked
or failed run produces no receipt. `--json` prints the receipt.

cm publishes each complete file only if its name is still available, with
`receipt.json` last. If the reader answered but its program then failed or was
interrupted, or recording spend, checking Git or publishing the result failed, look
for `recovered-<launch>.json` in the output directory. An answer that is not the
expected JSON is saved as `recovered-<launch>.txt`, and the error names the file.
If cm cannot save either file, it prints the answer on stderr. If only the receipt
fails, `result.json` is already available. Keep those findings for reference and
use a fresh directory for another run. Only a successful run can approve a merge.

## Checking Slack replies

`cm chat-cases cases.toml` sends real messages and files through signed-in
`playwright-cli` sessions. Run one suite at a time in the channel. See
`cm chat-cases --help` for a complete example. Use the folder each session
was opened from and keep logins out of the file.

Each case starts a fresh thread. cm checks the bot's messages across that
thread every two seconds and waits for ten quiet seconds before passing it.
For a multi-step case, choose a message count or text that requires the last
answer. A failure includes a thread link when cm knows the first timestamp.
cm never retries a send. Check Slack before repeating an unconfirmed one.

The exit code is 0 if all cases pass, 1 if any fail, or 2 for a setup or
identity error.

## A Claude operator

For a chat you can use while restarting the runner, run `cm operator run` as a separate
service on the machine that stays awake. Use the same local settings file as `cm run --loop`.
Here is one operator with two choices, in default order.

```toml
[operator.desk]
directory = "/srv/desk"
instructions = "/srv/desk/operator.md"
permission_mode = "plan"
model = "sonnet"
effort = "high"
profiles = [
  { label = "blue", config_dir = "/srv/logins/desk-blue", account = "claude:first" },
  { label = "gold", config_dir = "/srv/logins/desk-gold", account = "claude:second" },
]
```

Use absolute paths and keep login data and instruction text out of TOML. Each
`config_dir` holds a Claude subscription login. Give `account` the same name the loop
uses for that subscription, even with separate login folders. Claude and `codexbar`
inherit only `HOME` and `PATH` from the service. cm sets `CLAUDE_CONFIG_DIR` for the
selected profile and disables content logging.

Before each launch cm checks `claude auth status`, reads the selected login's
`codexbar` gauge and asks the quota API about that account alone. Set its
[reserves with `cm quota set`](#subscription-accounts-and-their-reserves).
Use the same epoch, API address, state directory and settings path as the loop so
the service sees its saved account holds. Restart the service for changes to the
operator table. An unread gauge, a hold or missing permission prevents launch.
At `weekly_limit`, check
the reported reset if available, wait or pick another profile yourself. The labels show
what's configured and carry no promise of remaining capacity. Messages use the chosen
subscription. The service declines paid push-through. While held, it checks usage once
a minute and still polls for instructions every 15 seconds. Launch readings disappear
after a minute or at their reset, whichever comes first.

```sh
cm operator run --settings settings.toml
```

The service uses the supervisor token for reports and admission. From another shell, use a read token for list and log, and
an operate token for changes (`cm token mint --key signing.pem --template operator --for 1h`).
Start also uses read to check for a link.

```sh
cm operator list
cm operator start desk
cm operator restart desk
cm operator fresh desk
cm operator restart desk --profile gold
cm operator log desk
cm operator stop desk
```

The service reports its profiles even before the first start. It polls every 15 seconds
and keeps the last instructions and chat through an API outage. List shows wanted and
observed state separately. After two minutes of silence the API omits the observation.
A successful request only establishes what the service should do. Start leaves a running
chat alone and waits up to 25 seconds for a link. Check `cm operator list` again if
Remote Control is pending. Open the link in the signed-in browser or phone. For a login
or first approval prompt, the service prints the command to run locally for that folder.
Log shows up to 50 supervisor events. Claude's terminal and chat stay private.

Restart and start after stop use Claude's saved session ID. Until Claude writes the first
message, cm reuses the reserved ID with the instructions file. It checks the transcript
file's size without opening it. Once cm sees a saved chat it only asks Claude to resume
that chat, even if the file disappears. Fresh and changes of profile use a new ID and
the instructions file. Start, restart and fresh accept `--profile`. Keep the
`.cm-operators` folder next to the settings file across service restarts. It holds a lock,
the last request, applied counters, local session ID and retry state for each name.
Run one service for a given name. After an unexpected exit cm backs off and retries the
same chat up to five times in an hour. Check log before requesting a restart. If Claude
cannot resume that chat, only request fresh if you want to start over. On stop, look for
`stopping` in log. Claude gets up to 30 seconds to exit and cm cleans up its process group
before reporting stopped.

### Remote Control verification

A Linux terminal probe with Claude Code 2.1.358 and an empty configuration reached the
theme chooser and then the login chooser. `claude auth status` reported `loggedIn: false`.
In a separate empty profile with onboarding marked complete, Claude asked
`Trust this folder?`. After trust and before any message, no session file appeared.
Reusing `--session-id` reached the `Not logged in · run /login` footer. Using
`--resume` reported `No conversation found with session ID`. Neither probe produced
a link. cm looks for the linked `/rc` indicator
described in the [Remote Control guide](https://code.claude.com/docs/en/remote-control).
If the terminal gives no link, cm checks `sessions/<pid>.json` in the selected profile
for the running Claude process. It uses `bridgeSessionId` only when `sessionId` matches
the launched chat. After a disconnect, cm ignores the same bridge until its ID or
`updatedAt` changes or the terminal shows a link again.
A process, terminal activity, a plain URL and a resume ID cannot establish connectivity.
After linking, cm confirms sign-out with `claude auth status` and only accepts activity
and context fields on the linked status row. The terminal signals after login have
only been exercised with a stand-in. With a provisioned login, check first approval
and the actual indicator, send a message through
the reported link, disconnect and reconnect, and confirm the same history and a new reply
on the phone after a long stop and resume.

## Runner

`cm run --once` prints model lane start counts, files faults and stalls, and checks the daily
copy. Add `--worktree <dir>` to work the ship lane. `--checkout` is an alias.

Three starts in a row on a lane that make no claim within ten minutes pause it with a fault. Only
starts the loop recorded, with the `run` token, count. An agent that records its own start with
the lane's work token, as `cm work` does without `--launch`, may just have found the lane empty or
full, so its starts neither count nor break the row. A lane served only by such agents is
therefore never paused for agents that die before they claim.

Start the runner with
`cm --epoch <epoch> run --loop --key <file>`. Passes normally start 60 seconds apart.
Set the interval with `--every <seconds>`. When an agent the loop started exits, the loop
starts the next pass early. While idle it also holds one read open for events that can
make work eligible. A wake checks demand again and can start workers without moving
the next full pass or repeating its maintenance. Dispatches start at least ten seconds
apart, even with a shorter interval. The lane table and the settings file are the ones [manual work](#manual-work)
uses, or those you give with `--lanes <table>` and `--settings <file>`.
For launchd, put the absolute path to `cm` and its arguments in `ProgramArguments`, set
`WorkingDirectory` to the loop directory, and point both `StandardOutPath` and
`StandardErrorPath` at the same absolute path to `loop.log`.

After the daily copy check, the standing loop uses its run token to archive eligible cards
that finished more than a week ago in its epoch. It tries on the first pass after startup
and on the first pass 24 hours after each try, even if that try failed. A repository
motorcade shares that schedule through the settings status file. The loop sets the cutoff
two minutes further back to allow for clock differences. If it archives any cards, it logs
the total. See them with `cm board --archived --all`. Cards brought back with
`cm card unarchive` stay visible.

To stop a loop for the night or for maintenance, send its process SIGTERM. It logs `cm run:
draining` once and starts nothing more: no agent, ship or merge, no release or
deploy, and no move to a newer cm. It keeps passing while work it started still runs, renewing
tokens and recording how each agent ended, and goes on with a release or deploy already under way
without waiting for its end. The drain waits for a deploy turn already sent. The next loop
makes any new request, including a retry. Behind a motorcade that wait lasts until the
motorcade ends. A drain still files faults, makes the daily copy and archives finished cards
when due. Once nothing it started is running it logs `cm run: drained` and exits 0. That can
take an hour or more. A second SIGTERM, or Ctrl-C at any time, exits at the next step and leaves
the work running with nobody renewing its tokens. Agents that an earlier process of the loop
started don't hold the exit.

When the owner calls a motorcade, `cm motorcade` drives the cards the owner names before
everything else, with the lane settings of the standing loop (requires cm-api 0.2.11 or newer).
Only the owner calls one. `--word` takes what the owner said:

```sh
cm motorcade --card A --card B --word "motorcade for A and B" --every 30 --key signing.pem --lanes lanes.toml --settings settings.toml
cm motorcade --repo example/widgets --card patch --word "motorcade for patch in example/widgets only" --every 30 --key signing.pem --lanes lanes.toml --settings settings.toml
```

Nothing checks who ran it. The words are a record: this run logs them as it starts, and the
standing loop's `holding starts` line and the refusal of a second motorcade quote them.

By default the hold covers the whole epoch. Only the named cards and their gates, bugs
and children can start. Filing faults and stalls, adjudication, releases, daily copies
and archiving wait.

With `--repo`, that family gets first use of free slots. Other starts in the repository
wait on every lane, including review and ship. Other repositories use the remaining slots,
even on the same lane. The motorcade keeps the ordinary loop's schedule for dispatch
and maintenance.
It checks each named card against the repository in its registered file before starting.
It reads the pinned commit in the lane table's checkout, fetching it if needed. Gates and
bugs follow their subject. A child has its own file and stays in the family even if its
repository differs. A start whose repository or ancestry cannot be established waits for
another look next pass. A claim can take an earlier descendant, so it also waits if it
could take a held or unverified card. The log says why.

Both forms follow the named family through shipment. The hold ends when none
remain live or all remaining cards are blocked. It names cards that need a person, wait on
outside work, or cannot start because of a paused lane, a detected fault, missing settings,
the spend limit or missing logins. A provider needs at least one registered account with a
local login folder. A named run also ends if the API holds every available login at a five-hour
or weekly ceiling. It waits for running agents, pending starts, lane capacity, hourly ceilings,
temporary API failures and unreadable gauges. The named run honors cancellations and
renews tokens. It stops on renewal failure.

An unmet `released` or `live` wait blocks a card in a whole-epoch motorcade.
On exit the motorcade names each such card, the wait, the release and any requested
version. The standing loop then resumes reporting facts. With `--repo`, the motorcade
reports those facts itself and can start the card once the API says it is claimable.

If a ship gate's repository has no merge
queue and takes no direct commits, the gate waits for a merge by hand once the checks pass.
The named run identifies the blocked gate and pull request on
exit, and the standing loop watches for the merge. SIGTERM
drains a named run as it does a loop, and it logs the cards it left unfinished.

For the hold to work, the standing loop must already be running this version of cm or newer.
Both loops must run on the same machine for the same epoch and share the same
`XDG_STATE_HOME` (runner state defaults to `~/.local/state/cm`). The standing loop
finishes its current pass and yields its passes to the motorcade. Existing workers continue.
The standing loop resumes on its next pass after the hold ends, even if the motorcade
was killed. A repository motorcade that sent a deploy check can stay up after releasing
the hold to record the answer or timeout. The next pass uses the result.
A second named run reports the holder and exits. `--refresh-from-brew` belongs to the standing loop. A named run keeps
the version it started with, and replacing its process would release its locks.

On the runner's machine and login, `cm board` and `cm why A` read the same state directory.
They show the active motorcade's roots, pid and UTC takeover time alongside the API's answer.
In JSON, `local_motorcade.starts` lists competing starts as `held` and uncertain ones as
`unknown`. A repository hold adds `local_motorcade.repo` and marks priority starts as
`family` and other eligible starts as `free`. Both commands use the runner's latest
selection for that hold. A card the runner has yet to classify shows as unknown.
With `cm board --archived` this stays under `board`. The board uses only live rows.
For a whole-epoch hold, `cm why` can read up to eight more cards per snapshot to follow
missing subject or parent links. The owner's words stay in the log.

While the standing loop waits it makes no passes, and its status file says each minute, under
`waiting_at`, that it waits. SIGTERM ends it at once if nothing it started is running, and
otherwise once that work has ended, whether or not the named run has. The named run goes on.

Each pass rereads both configuration files and renews matching managed tokens due within six hours. Before
checking demand, the loop also creates missing work tokens for model lanes and the ship
script in the table. New and renewed tokens last 24 hours. The loop skips `disputes`, `mac`,
`admin` and any ID listed as a person, even if another row uses that ID for a model or
script. IDs are compared without regard to ASCII case.

The lane table uses the same format as `cm epoch apply` and supplies each lane's harness,
model and effort. Keep it in a Git checkout of the card files' repository: cm reads the card
files from there. A `claude-print` kit, its `also` engines included, names each model by its
full ID, such as `claude-opus-5-6`. cm refuses a table with an alias like `opus`, whose model
can change without an edit. The runner settings map each harness to its command. Model lanes use either `codex-exec` or `claude-print`.
For lanes with `adopts = true`, the runner starts `cm work --direct`. The agent checks that
`.cm-direct.toml` on the origin's `main` grants direct commits for the claim's target repository.

A kit can list more engines in `also`, and a card can name one of their models:

```toml
kit = { harness = "claude-print", model = "claude-opus-5-6", effort = "high", also = [
  { harness = "codex-exec", model = "example-model", effort = "high" },
], recipe = { template = "worker", rules = [], skills = [] } }
```

On such a lane the loop reads each card before it starts it, which takes the `read` token, and
starts it on the engine it names: that harness's command with that model and effort, on that
harness's account. A card that names no model, a gate or bug card, and a model the lane doesn't
list all run on the lane's first engine. A card whose engine's accounts are all held takes no
slot, so the next card on the lane goes, and it starts once its own account has room, even while
the first engine's is held. A card the loop still can't read after retries waits for the next pass.
Every engine needs its command in `[harnesses]`. A missing command holds the lane as a fault
naming the harness. A quota hold affects only the engine that needs that provider. If the card's
model changes between that read and the claim, the agent runs nothing and gives the claim back
as a setup failure, which spends no attempt. The next pass reads the card again.

Each loop starts its agents from its own copy of cm, in `loops/<n>` under the epoch's runner
state, so a `brew upgrade` or `brew cleanup` changes nothing for a loop that is running.
Add `--refresh-from-brew` to have the loop follow releases. An epoch has one such loop on a
machine, and its copies and the record of the last version that worked are always in
`loops/refresh`:

```sh
brew install dekopon-agents/tap/cm
cm run --loop --refresh-from-brew --every 60 --key signing.pem --lanes lanes.toml --settings settings.toml
```

Between passes, and no sooner than ten minutes after the last refresh, the loop runs `brew
update`, then `brew upgrade` for `dekopon-agents/tap/cm` alone if the formula has a newer
version than the loop runs. `brew update` also refreshes Homebrew itself and its other taps,
and no other package is upgraded. The loop copies the installed binary into its folder and
checks that the copy reports the formula's version and a commit. It then runs the copy's `cm
api check`, which compares the API document the release was built from with the live API's
`/openapi.json` and refuses a release that cannot read every answer the API can send, and the
copy's `cm run --loop --check` with the loop's own arguments. Last, the loop replaces itself with
the copy, using the same arguments and the epoch, lane table, settings file and interval it
started with, even if the defaults in your config have changed since. Running agents finish on
the version they started with.

`cm run --loop … --check` reads the arguments, the key, the settings and the lanes as a start
does, and exits 1 with everything this cm refuses. That includes a lane, or this epoch's
readers for adjudication, that could start nothing with these settings, but not a lane they pause. It also
tries the [permissions](#what-agents-may-do) on the installed harnesses, without a model. It
starts no work, calls no cm API and keeps nothing it writes. With `release-each` it lists the
resulting release names. For enabled deploys under those patterns it also asks `gh` to read
each pin file on the deploy repository's `main`. Uncovered pins and failed reads are warnings,
so they leave the settings usable even during an upgrade. You can check an edited file too:

```text
cm: release: [release.app]: unknown field `renamed`, expected one of …. lane build: harness codex-exec has no command in settings
```

While that loop runs, a second one with the option for the same epoch is refused at start:

```text
cm: another loop with --refresh-from-brew already runs for demo on this machine: stop it first, or start this one without the option
```

Agents of a stopped loop do not count, so a restart need not wait for them.

A restarted loop runs the version its launcher names. If that is not the last one that finished a
pass here, the loop first checks it as a refresh does, against the version Homebrew installed it
as, and goes back to the last that worked if it is refused. A release that refuses an argument goes
back the same way. If the record of that version, or its file, cannot be read, a refused release
stops the start instead.

The loop needs `brew` on its `PATH`, and no checkout or compiler. The running version stays when:

- the formula is pinned (the loop never unpins it) or its version is not newer
- Homebrew's `cm` came from another formula
- the new binary fails a check, refuses the loop's arguments, settings or lanes, or does not start
- Homebrew is missing, fails, holds its lock for another process or does not answer in time

`cm run: keeping cm …` gives the reason once, until it changes, and the loop tries again at the
next refresh. `cm run: running cm …` and `cm run: handing over from cm … to cm …` name each
version, its commit and the file it came from. To go back, start the loop without the option.
Loops of different epochs can share one Homebrew: one upgrades, and the others copy what it
installed.

```toml
[run]
ceiling = 6

[harnesses]
codex-exec = ["codex", "exec", "--json", "--model", "{model}", "-c", 'model_reasoning_effort="{effort}"', "-"]

[prices]
"example-model" = { input = 2, cached_input = 0.5, cache_write = 3, output = 8 }

[repositories]   # only what lives somewhere other than git@github.com:<owner/name>.git
"owner/another-repository" = "/path/to/another-repository.git"

[references]
"owner/another-repository" = "/path/to/another-checkout"

[lanes.example-worker]   # only a lane that differs
ceiling = 2

[lanes.example-idle]
ceiling = 0              # paused
```

Every model lane in the lane table runs, and so does `ship`, whether or not the settings have a
table for it. A lane's table is for a difference: its own `ceiling`, or what `ship`
needs to know about a repository. To keep a lane quiet, or to leave it to another loop, set
`ceiling = 0` in its table: it starts nothing, its running agents finish, and the log says
once that the settings pause it.

The loop keeps its folders beside the settings file, and makes them as it needs them. A lane's is
its name in lower case:

| Folder | What is in it |
|---|---|
| `trees.noindex/<lane>` | the lane's clones, one for each launch |
| `logs/<lane>` | the lane's launch logs and setup records |
| `adjudicate/sessions`, `adjudicate/logs` | [adjudication](#adjudication) sessions and their logs |
| `preceptor/sessions`, `preceptor/logs` | private [forecast](#sealed-forecasts) checkouts and pending answers, and the readers’ logs |

The settings of an older cm named these, with `worktrees`, `logs` and `sessions`, and gave each
Claude lane a `profile`. cm refuses those keys, all in one message that says what replaces each.
A lane those settings kept quiet by leaving it out now starts, unless it gets `ceiling = 0`.
If yours were somewhere else, let the agents finish, then move each folder to its new place or
link it there, before you start the loop: it looks for saved reports and earlier attempts only
there.

`[prices]` needs a row for every model a model lane's kit names, `also` engines and Claude
models included, in US dollars per million tokens. The loop reports a lane without one as a
fault, `model example-model has no [prices] row`, and starts nothing on it until a pass finds
the row. Other lanes go on. A model the harness uses by itself for side work needs no row.

Ships start once the lane table has a `ship` lane. After claiming, each ship
script makes its own temporary clone of the gate's repository. If the clone fails, the script
gives the claim back with a reason that names the repository and its address, without spending
an attempt. The loop skips shipping on the next pass that sees the gate available again, then
retries with backoff. It saves that skip beside the launch log. Another successful setup resets
the backoff but leaves the skip in place.

The loop fills the ship capacity in the lane table as demand allows. Each ship
uses the ship token and the target repository's merge queue, writes to
`logs/ship/<launch>.log` and can finish after the loop exits. A restarted loop
counts ships still holding their log locks against that capacity.
Ship lands a card only through a merge queue on the target branch, or in a repository that
takes direct commits (below). Anywhere else it judges the checks the same way, and once they
pass it gives the claim back with `until = "pull"`. Its note names the pull request, the
reviewed head and why a person must merge it. Other cards go on shipping. The standing
loop checks the pull request with the other facts each round, without opening a bug or starting a review.
An unreadable pull request keeps the gate waiting.

Once the loop reports the merge or close, the next demand read can start ship again. Ship reads
the pull request again. If it reopened, ship can wait again. If it closed without a merge,
ship reports `fix`. For a squash or merge commit, ship checks that the merge's tree is
the reviewed head put on its first parent. If it differs, ship asks a question naming
the merge commit.

On an older API that refuses the wait, ship asks for the merge in `cm queue --lane triage`.
The loop still watches unclaimed questions from earlier versions. It resumes ship after
a merge and leaves a pull request closed without merging to triage.

If the repository takes direct commits and the maintainer has already merged the pull
request, ship checks the same tree and waits for the named workflows on the merge commit.
If a run fails, ship asks and leaves the decision to revert to the maintainer.

When a lane's first stage is a check, the ship lane judges that too, before any review reads
the change. It reads the required checks at the submitted head and gives `accept` once all
have passed, or `fix` naming the ones that failed again after the one re-run. If the pull request
conflicts with its base before the checks pass, the check reports `conflict`. The merge costs
no review round and the reviewers read the merged head.
Checks that haven't all reported after two hours are a question. GitHub allows no
branch rules in a private repository on its free plan, so nothing is required there: the check
judges every check the head has reported, and accepts a head that reported none. A check puts
nothing in the merge queue and merges nothing. It holds one of the ship lane's slots while CI
runs, so raise that lane's `capacity` when you add one. Name the gate `check` and its lane
`ship`: the loop runs no other script lane, and reports one with waiting cards as a fault.

For a queued repository, set `summary` to the required check that reports the results of
other jobs. When it fails, or finds no runner itself, ship inspects the jobs behind it for
failures, cancellations and timeouts. Without this setting, ship treats each failed check
as its own job. A `fix` for a failed summary names the jobs behind it that failed, five at
most: `CI result (docs, test)`.

When the queue drops a pull request for a failed required check, ship reads the failed
steps of the whole Actions run, including jobs behind a summary. If Cargo says
`could not compile`, ship reports `conflict` at once, naming the check and the first error.
For other failures, unreadable logs, timeouts and cancellations, ship puts the reviewed
head in once more if it still merges cleanly. The card's note names the checks and where
they ran. If a check fails after that, ship ends in a conflict that names it. Any other
second drop asks, naming both.

If every unsuccessful job was cancelled with no steps and no runner, ship asks GitHub
to run the jobs again when the run finishes. This leaves the head's one retry for a
real failure. The wait continues across two-hour passes without spending an attempt.
`cm why` shows the check, when the wait began and how many times ship has asked, and the
[owner's page](#the-owners-page) shows the wait. If GitHub keeps refusing the re-run, ship
asks for help.

```toml
[lanes.ship.repositories."dekopon-agents/dekopon"]
summary = "quality (stable)"
```

A repository that takes direct commits ships without a queue. It says so itself, in a
`.cm-direct.toml` at the root of its `main`, the file `cm work --direct` checks too:

```toml
repository = "owner/repository"
workflows = ["CI"]   # optional: the runs a landing waits for
one_at_a_time = true
by_hand = ["config/agents/careful.yaml", "config/skills/careful/"]
```

Upgrade the loop before adding `one_at_a_time` or `by_hand`. Both are optional.
Older versions of cm refuse keys they don't recognize.

With `one_at_a_time = true`, ship checks the named workflows on `main` before
each new landing, whoever pushed the commits. It notes the run it's waiting for
and checks again each minute, up to `direct_wait_minutes`. A full page of 100
runs can hide older ones, so ship also checks each active status before it
proceeds. A completed run no longer blocks the landing, even if it failed.
Without this key, ship checks runs only after landing. Direct submits skip
the workflow checks.

`by_hand` lists literal paths from the repository root. End a folder with `/`.
Ship checks changes since the reviewed head's merge base with `main`, counting both
names of a rename. Conflicts go to the merge worker first. If the head merges
cleanly and any paths match, ship names them and waits for the maintainer to merge
the pull request. The loop resumes ship after the merge as described
above. A direct `cm submit` checks the rebased change and refuses to push it
if any paths match.

For a direct landing, ship puts the reviewed head's changes on main as one commit, pushes it without
force to origin's one URL (once more if main moved), and waits for the named workflows'
runs on that commit, up to `direct_wait_minutes` under `[lanes.ship]` (default 45). With
no `workflows` it waits for none. Without the file, ship uses the merge queue. A file
that cm can't parse, or that names another repository, stops the ship with a question
that says which. Ship reads the file again before each push, on the commit it pushes
onto, and waits for the workflows named there: if the file has gone, nothing lands and
the next pass takes the queue, and a revert whose main no longer grants it asks instead.
cm refuses settings that still have `direct` or `workflows`, naming each line to delete.
A pull request based on another branch lands nothing.

Ship checks named runs on the landed commit. For a push it made, ship compares
that commit with its parent and reads the workflows from the landed tree. On restart
it uses the workflow names from the verified parent's grant. A listed run always
takes precedence.

If a uniquely named workflow is absent from the first listing, ship notes
`excluded by paths` when every change misses every positive push pattern.
A negative pattern can remove a match, and a later positive can add one back.
For `packages/**/*.yaml`, a change outside `packages/` is a definite miss.
A change inside leaves the match uncertain.

Ship can confirm matches for literal files, `src/**` and `src/**/Cargo.toml`
(including `src/Cargo.toml`). If a confirmed match still has no run after five
minutes, ship finishes watching the other runs and asks for help. When a match
is uncertain, ship counts a missing run as passed after five minutes. The same
wait applies to a maintainer's merge, changed workflow definitions, duplicate
names and comparisons ship can't verify.

When the runs pass and the forge's own main holds the commit, ship closes the pull request with a
comment naming it. If the head or base has changed, ship leaves the pull request open
and asks the maintainer to review the change. The commit stays on main.
For a commit ship pushed, a red run lands a revert as a new commit
and ends the gate in `conflict`, naming the run and the revert, as a queue's failed
checks do. A cancelled run asks instead. Ship notes each commit before pushing it, so
a rerun after a crash never lands twice.
`cm run --once --settings <file>` reads `[lanes.ship]` too.
Ships use no model or usage gauge.

Each model or ship lane has a rolling hourly ceiling of six wasted starts by default. Set
`ceiling` to a positive integer in the lane's table to override the default on the
next pass, or to 0 to pause the lane. A malformed ceiling line holds just that lane. The optional `[run] ceiling`
sets the shared default. Zero there pauses all starts.

The loop charges a start when its claim is released or lapses without a submission,
verdict, bug result or ask. Unresolved starts reserve slots. A counter reset leaves
a claim active. Agents started together claim in order, including a retry
with a client base. Once a claim succeeds, checkout and work can overlap with
the next claim. An agent that exits without a claim frees its card and slot on
the next pass. For ten minutes after a start, both modes check events for a claim
that arrived after demand and leave its card and slot to that agent. Until a
claim arrives, the loop can recover the requested card from the launch’s
`.setup.card` file beside its log. For pending starts it cannot identify, including
older launches without this record, it skips the first remaining cards in demand order. The one-off count still charges every start in the last hour.

cm clones `owner/name` from `git@github.com:owner/name.git`, in lower case, so a repository the
lane table lets a lane's cards name needs nothing in the settings. On a machine with a GitHub
token and no SSH key, have Git use HTTPS for those addresses:
`git config --global url."https://github.com/".insteadOf "git@github.com:"`.
The optional `[repositories]` table is for a repository that lives somewhere else. Its names
ignore case, with one entry per repository, and each origin is an absolute local path or a
network address. Use Git's credential helpers or SSH keys for authentication: an origin must
omit inline credentials. A lane has no `origin` or `checkout` of its own. cm refuses settings
that still have one, naming each lane and line to delete.

If a repository is slow to clone, add an optional `[references]` entry naming a copy of it
on this machine by absolute path. When the
loop's agents and ships clone that origin, they take the objects the copy holds from there and
the rest from the origin. The new clone keeps its own
objects, so the copy can change or go away. The commit still comes from the origin, so an old
copy only saves less time. If the path holds no repository Git can use, such as a missing or
shallow one, the clone is an ordinary one. Manual starts do not use these entries.

Register each subscription with [`cm quota account add`](#subscription-accounts-and-their-reserves).
Login order is provider-wide. A change to order, reserves or permission to spend applies to
the next start, including another start in the same pass. Agents already running keep their
login through later passes and upgrades of the loop.

For each agent, including readers for adjudication, the loop uses read to list the accounts
and run to ask the API for admission. It can reuse the list for one pass. For the provider with work,
cm reads the local logins in parallel with `codexbar`. It sends the host name, login status and
available windows (5-hour `usage.primary` with `windowMinutes = 300`, weekly `usage.secondary`).
It can reuse a reading for five minutes with its original host and time. Every distinct start
gets a fresh decision. A hold names the API's reasons. Expiry, a new vendor refusal or a sign-out
during setup also stops the launch.

If the API doesn't answer or returns a server error, the loop logs `sending again` before
each retry. It allows up to 40 seconds per read so it can try again after half a minute
offline. This covers each epoch's spend total when a limit is set, demand,
events, the board, the card read to choose an engine, the account list and admission.
Each admission retry asks for a fresh decision. If admission still fails, that provider's
remaining starts wait for the next pass. If the account list stays unreadable, all model
starts wait, including adjudication and preceptors. The loop continues its other duties.

Codex uses the default login. The account `claude:example` needs a local `~/.claude-example`
folder. The agent receives the chosen folder in `CLAUDE_CONFIG_DIR`. Every Claude that cm
starts also gets `CLAUDE_CODE_BASH_EDIT_DIFF=0`, which turns off Claude Code's file-diff
watcher, a `git fsmonitor--daemon` that can outlive its session.

If neither window is present or a window lacks a numeric `usedPercent`, the reading fails.
cm retries once. It checks `codex login status` or the profile's `claude auth status`
even with a cached reading. Each command has a 30-second limit and makes no model call. cm sends
the login without a reading on failure or sign-out. The loop logs an unread gauge once
and reports recovery.

A confirmed sign-out stops new starts on that login. The loop remembers
the sign-out across restarts and checks status each pass before reading that
gauge again. It logs recovery and explains switches when work starts on a
different profile. `cm work --until-dry` keeps the same checks and notices
between cards for the life of the command. Running agents continue. An agent
that reports an expired login before using any tokens and leaves no valid result
gives the card back without spending an attempt or changing the lane's failure
count.

Sign in on the host named in the notice. For example, run
`CLAUDE_CONFIG_DIR=~/.claude-example claude auth login` for `claude:example`,
or `codex login --device-auth` for Codex. cm warns once within three days of a known login expiry.
It uses `loginExpiresAt`, falling back to `claudeAiOauth.refreshTokenExpiresAt`
in the profile's `.credentials.json`. After starts, the loop also checks idle
and backup profiles, including those for adjudication. It rechecks a known end when
the warning is due and tries again daily if the end is unknown.

Use `cm usage codex` or `cm usage claude:example` to ask whether that account can
start one more job. The command needs an epoch, read and admit. It prints the API's
reason and exits non-zero if held. The answer reserves nothing. `--settings` checks the
file for obsolete settings and selects the loop whose local refusals to include. By default
cm looks for refusals for the configured settings path. `cm work`, `cm review` and
`cm card check` use the same admission route with the lane grant for work and review,
or admit for a check. They check again for new refusals
and sign-outs just before dispatch. A confirmed sign-in clears older sign-outs for these
commands even before the next loop pass. Draft checks still use plan for planning and delivery.

The loop logs one event per line to stderr at `info` by default. Its first line,
`cm run: start, cm <version> (commit <sha>)`, names the build, and a handoff starts with its own.
It records pass starts and durations, each agent's PID, log path, harness, model and effort, token renewals, faults and stalls.
Use `RUST_LOG=cm=debug cm run --loop …` for API routes, statuses and timings, demand,
event counts, gauge readings and starts blocked by capacity or pending launches.
Only the loop uses this filter. Harness output still goes to the agent's launch log.

For each lane with work left, the loop logs a hold once for a fault, a pause in the
settings, an API quota decision or an hourly ceiling. A changed reason, an agent launch,
a pass with no claimable cards on the lane or a restart lets it announce a hold again.
Capacity alone produces no hold line. On a lane with several engines, a card can wait
for its own provider while other cards start.

If demand, events or the board cannot be read after retries, lane starts wait for the next
pass. The loop logs `Skipping starts` once until the read succeeds and remembers the
previous lane holds. Preceptors also need demand and events and retry their own board read.

After a day without an epoch write, both modes file at most one stall per lane per pass.
Starts, `archive` and `unarchive` don't count as writes in the epoch or a card's history.
Both modes try cards in claimable order until a filing succeeds.
They skip cards covered by pending or newly confirmed starts and lanes where the
pass filed a fault. A newer card write, lease end or met date in demand delays that
card's stall. A fractional date counts from the next whole second.
The loop also skips lanes it holds this pass for an account gauge or failed
setups. An existing pause, an hourly ceiling or a failed board read still allows stalls
unless the loop is holding all starts for spend.

An agent, including a reader for adjudication, can report a vendor refusal even after the loop renews itself.
The loop sends the latest usage refusal for that login for at least 30 minutes and until
a later local reading has every window below 100%. It keeps that evidence across restarts.
`cm work --until-dry` also reports its own refusals between cards for the life of the command.
A refusal before any token use costs no attempt.

### Migrating runner settings

`cm run --loop --check` lists obsolete keys together. Renewal keeps the previous cm
until you remove them. The diagnostic only prints guidance. Use the admin token to
make the intended changes, then check them with `cm quota account list` (read).

- Delete `profiles` under `[run]`, lanes and adjudication kits. Use a single provider-wide
  order, for example `cm quota set claude:example --first --reason "prefer this login"`.
  Conflicting lists cannot be reproduced.
- Delete `[reserve]` and its entries. For example, use
  `cm quota set claude:example --reserve five-hour=10 --reserve weekly=40 --reason "keep room"`.
- Delete `push_through`. Only with the owner's word for that login, use `cm quota set`
  with `--past-full`, the original end as `--until` and a reason. **This can spend money.**
- Delete `gauge_override`. Its substitute usage percentage has no replacement.

An agent claims without a base commit, then clones the claim's target repository. A claim
that names no repository, and a review of a `replace`, get the card files' repository, cloned
from the origin of the checkout the lane table is in.

If a loop agent's clone after its claim, or a ship's, fails or reaches its ten-minute limit,
cm removes what that try left and clones once more without `[references]`. A second failure
gives the claim back. A clone before the claim gets one try, so a damaged local copy fails
those starts, with Git's error in the setup record, until you remove its `[references]` line.

The lane table must be in a Git checkout of the card files' repository, with an `origin` that
follows the same rules as the others. The loop refuses to start on any other table, as does
`--check`. If the API refuses a claim with `no_base`, the agent takes the first claimable card in
the lane's queue, or with `--card` the first that is that card or under it. It reads the card's
`repo` from its file in that checkout, at the commit the card is registered at, and accepts only
the bytes that match the registered hash. A gate or bug card's file is the one of the card it is
about. The agent then clones that repository and claims again under the same launch with its
`main` tip. If the checkout lacks the commit, the agent fetches that commit from `origin`, and
no branch or file there changes. If the file can't be read, nothing is claimed: the start is a
setup failure that names the card, the commit and the checkout, and is retried with backoff.
A manual `cm work` does the same with its own lane table.

If the claim's target has another address than the one cloned, because the card was edited in
between, the agent gives the claim back before starting the harness. This release and releases
for clone, fetch or checkout failures after claiming spend no attempt (API 0.2.2). If a
preflight is claimed before cloning and has no target base, its verdict names the selected
origin's main tip. If Git leaves a
new launch directory, the agent can keep an unanswered release in `.cm/unsent.json` for
`cm work --resend --worktree <clone>`, even if Git failed to check out files.

A bug card's `replace` names the commit where its most recently created child in front was
registered with `cm child --front`, even under an earlier claim. `cm` reads that commit from
the child's create event because the review needs the successor's card file.
`cm bug-result replace` needs no `--commit`. If supplied there or to `cm answer replace`,
it must match the registered commit. A `resume` or a lane bug's result still defaults to
the worktree's `HEAD`.

A `resume` or `replace` says why in one line: `reason` in an agent's `.cm/result.json`,
`--reason` with `cm bug-result`, or `--summary` with `cm answer`, which also keeps it as a
claim note. An agent's `resume` or `replace` without one gives the claim back. A lane bug's
result has none.

When a reader lays out a review's, ship gate's or preflight's worktree and origin
refuses the commit as an object it does not hold (Git's `not our ref`), the reader gives the
claim back once and the next pass pauses the lane with a fault naming the commit and the
origin. Any other failed fetch is an ordinary setup failure, retried with backoff.

Only `cm run --loop` starts merge work. When a check or ship gate reports `conflict`,
the builder on `merge` checks out the head that gate judged from origin in a fresh clone.
It can resume at a later branch tip if the first commit after that head on the
first-parent line merges main into it. The builder submits to the existing pull request
only if the branch still points to its starting tip. Merge clones never supply or
inherit work from other attempts.

When the finding is `conflicts with the base`, `cm` first tries the merge itself, with
[Mergiraf](https://mergiraf.org) as Git's merge driver for that one command. No Git settings
change. If no conflict is left, `cm` runs `rustfmt` on just the merged Rust files that Git alone
couldn't merge. The push note says which files changed and where a missing or failed formatter
left Mergiraf's text in place.

`cm` pushes the merge, waits for the pull request's required checks for up to two hours,
and submits it once they pass. No agent starts. If a conflict is
left, or a check fails or doesn't finish, the lane's agent starts in the same claim, from the
head the gate judged, and reads what was tried and why it wasn't enough. `cm` never forces a
push. If its own merge is already on the branch, it submits the agent's with one commit on
top that ties the two together, with the agent's files.

The loop's log and `cm card show` say which it was, with the Mergiraf version and the files Git
alone leaves in conflict:

```text
cm run: merge: card-1 merged by cm as 1f0c…, with no agent: main's 9ab3… with mergiraf 0.20.0; Git alone conflicts in src/lib.rs
cm run: merge: card-2 goes to an agent: mergiraf 0.20.0 merged src/lib.rs and left a conflict in src/main.rs
```

The log says `merged by cm` once the API has taken the submission. The card's note is written
just before, so on a card that has both notes the last one holds.

The Homebrew formula installs Mergiraf. Without `mergiraf` on the loop's `PATH`, the agent
starts at once and the log says so.

The loop steps over a waiting merge while another card's change to the same repository is
about to land and would leave it with a conflict it doesn't have with `main` now. It starts
the next card in line instead, and this one once that change has landed or left ship, or after
three hours. A change is about to land when its ship gate is being worked or waits on nothing,
or when a builder on `merge` has it. The loop compares the submitted heads in a bare clone of its own,
under `landing` in the epoch's state folder. The log names the change and a file. If Git can't
compare them, the merge starts and the log says why. `cm motorcade` never steps over a merge in the named family.

Agents fetch and push through the origin they cloned. Each agent uses
an independent clone at `trees.noindex/<lane>/<launch>` and appends output to
`logs/<lane>/<launch>.log`.
For ordinary work on a branch, the next attempt starts in its own clone with the commits
on that branch from the newest matching earlier clone. If the earlier clone has that
branch checked out and no merge in progress, `cm` commits its pending changes in the
new clone before the agent starts. If no matching clone remains, the retry starts from
origin. All other attempts, including direct work, start clean.
If a restore leaves two matching clones for the same earlier generation of a card, `cm`
releases each retry as ambiguous until someone moves the stale clone out of `trees.noindex`.
The release reason names both launches. Ctrl-C lets an in-flight start finish through its
API retries and launches its agent if confirmed. Agents already launched finish independently.

An agent that is killed, or that ends with its report unsent, leaves its claim open. On each
pass the loop looks at the open claims of the launches it started, ships included. If the
launch's log is on this machine and no process holds its lock, the agent has ended: the loop
sends the report saved in the clone's `.cm/unsent.json`. If there is none, or the API gives a final refusal,
the loop releases the claim, which spends an attempt, and the card can start again on the next
pass. A final refusal, whether the worker or the loop received it, goes in the release reason
with the operation, API code and explanation. The loop retries only the release after that.
If the API doesn't answer, the grant cannot be read or the API refuses its permissions,
the claim and report stay for the next pass. Remint the worker grant and the loop
will send the saved report. An older worker can use a grant with new permissions. A launch with no log here is left alone, since another machine may be running it. So is a
model lane's launch whose log is not in this loop's own `logs/<lane>`: the loop that started it,
with settings in another folder, knows where its clone is. The loop also leaves a claim, and says
so on each pass, if it cannot read the saved report or the settings.

When an agent's harness ends, on its own, at the lease cutoff or on a cancellation, `cm` ends
every process the harness started that is still running, in other process groups too. If there
were any, the launch's log says so in one line, with the launch, the card, how many and the
programs' names. Two programs that others share stay: the compiler cache's
`kache-engine daemon run` and Git's `git fsmonitor--daemon`. If the
agent itself was killed, the loop does this on its next pass, whatever became of the agent's
claim, and says so in its own log. That applies to adjudication too. `cm` finds the processes by
`CM_HARNESS_RUN` in their environment, and while the harness runs by their parents and process groups.
A service an agent is meant to leave behind has to be started by something else, such as `launchctl`.

For each harness run with a launch, including retries, reviews and adjudication, `cm` sets
`TMPDIR` to a new private folder inside its own temporary folder. Keep nothing there that you
want to save. Once the harness and its leftover processes have ended, `cm` removes the folder
and everything in it. If a shared daemon from that run is still using it, `cm` leaves the
empty folder in place. If the worker was killed, the loop checks on its next pass. It can
clean up only if it still knows the launch, uses the same temporary folder and can lock the
local launch log.

A builder with a finished result reads `main` and the pull request before it pushes a branch. If
`git fetch` or `gh` fails there, it tries again, at most a minute apart, until ten minutes before
the lease ends. It never repeats a push, and a direct commit to `main` stops at the first failure.
If the card is cancelled in the meantime, it pushes and reports nothing.
It finds, reads, opens and edits the pull request through the REST API of the host `origin` names,
with `gh api`, so it also submits from a machine whose GitHub proxy refuses GraphQL.

When a loop pass sees a card cancellation, it asks that card's agent to stop, even
after a loop restart. The harness gets the same five-second grace period as at lease
cutoff. The agent leaves the clone intact and skips reporting. A cancelled ship
script stops polling without sending a verdict or removing an existing queue entry.

After an agent exits, the standing loop or repository motorcade removes Git-ignored
scratch files from its clone and from checkouts under `.cm/`, using each checkout's own ignore rules.
Files tracked by an enclosing checkout stay even if the inner checkout ignores them.
Cleanup includes logs under an ignored `target/`. Ignored `.gitignore` files stay, also
inside ignored folders, because they can be all that makes untracked work visible. Keep
work you want to recover in tracked or unignored files.

Once the card finishes, the loop removes the clone and those checkouts together,
leaving cm's records in `.cm/`. It keeps them all and logs why if any has pending changes,
untracked files, saved submodule repositories or commits it cannot verify on its origin.
A linked worktree or a nested checkout outside its immediate parent's `.cm/` also
keeps the clone. The loop preserves a nested run's `.cm/` even after its checkout
is gone. It clears ignored builds beside those records and keeps the group if
removing any checkout would erase untracked or ignored records. A nested `.cm/`
containing only clean, published files lets the checkout go.
The loop checks origin's current branches, tags and pull request heads, so a squash
merge can leave proof of publication even after the branch is deleted. Remote-tracking
refs alone prove nothing. For direct pushes, cm records the commits it rebased and
checks that the pushed commits are still on main and carry the same changes.
If `git clean` times out and cm stops its process group without error, the loop gives
the other clones their turn, then tries again in a later pass. A clone and all its
checkouts under `.cm/` share one retry. A second timeout or any other failure to
clear scratch leaves the clone on disk. The loop logs why it keeps a clone once,
then leaves that clone alone until the loop restarts.

The loop also clears ignored builds when a forecast reader exits. Once the card finishes,
it checks publication against the repository named in the registered card file, leaving
the checkout remote-free. The reader’s records, logs and any pending answer stay.

The same cleanup applies to individual clones in an adjudication session. When the
session ends, the loop also removes build folders marked with `CACHEDIR.TAG` outside
checkouts. Session notes and records stay. Ship clones and hand-launched agents are exempt.
After starting its agents, the standing loop or repository motorcade runs one cleanup
sweep alongside registration, releases and later passes. It clears scratch first, including
for newly exited agents, then checks worker clones for removal in launch order, oldest first.
After 30 seconds it finishes the current visit and leaves the rest for a later pass.
A named run, shutdown or handover waits for cleanup to finish. A Homebrew upgrade carries
the sweep's place forward. The new version checks the card and publication again before
removing a clone. Restarting the loop gives retained clones another turn.

After three consecutive model setup failures, the loop prints a hold with the latest error on each
pass. It retries one setup at a time. The wait starts when setup fails and doubles from one
pass to two, then four, up to ten minutes.
A reader that checked nothing counts toward the same streak. Any other reader result
or a successful setup for other work clears it. The loop checks for completed setups between starts
and during API read outages. On restart it uses API start history and local setup records
to recover the streak. It keeps the saved retry deadline or calculates it from the last
failure if no deadline was saved.

After client setup, the loop checks the setup hold and API permission again
immediately before sending a start for the first time. The start is then in flight.
A third failure recorded later holds the next start on that lane. The loop still retries
the same launch if it gets no answer.

The runner registers its log directories under `$XDG_STATE_HOME/cm` (default
`~/.local/state/cm`). Both run modes check the setup records alongside those logs before
counting unclaimed starts for the watchdog. At ten consecutive failures, the loop saves an
alert that `cm board` shows on the runner host, including failures before a claim. When the
API has the history, the board also shows each lane's total setup releases.

### What agents may do

Agents run without a sandbox, and a model of the harness's own judges what looks risky. One file,
`permissions.toml` in the folder above the lane table's, tells the judges of both harnesses what
is ours and what is fine. cm reads it whenever it reads the lane table, so an edit reaches the
next agent without a restart. Each list may be left out, and any other key is an error:

```toml
trusted = ["Every repository in github.com/example belongs to the owner."]
allow = ["Building and testing in the agent's own clone."]
stop = ["Starting a release."]   # unless the agent's task asks for exactly that
look_at = [["git", "push"], ["kubectl"]]   # the first words of commands Codex shows its judge
```

A harness line asks for it with `{permissions}` as an argument of its own, which cm replaces with
as many as that harness needs:

```toml
[harnesses]
codex-exec = ["codex", "exec", "--json", "--model", "{model}", "{permissions}", "-"]
claude-print = ["claude", "-p", "--model", "{model}", "{permissions}"]
```

- **`claude-print`** gets `--permission-mode auto --setting-sources project --settings <path>`. The
  path is `.cm/claude-settings.json` in the agent's folder, which only its owner can read. It
  holds `claude-settings.json` from beside `permissions.toml`, if there is one, with `autoMode`
  added: `trusted` as `environment`, `allow` as `allow` and `stop` as `soft_deny`, each after
  Claude's own list. Claude's judge sees every command, so it gets no `look_at`.
- **`codex-exec`** gets `--ignore-user-config --strict-config -s danger-full-access`, so the
  settings in your own `config.toml` don't count, and `-c` settings that turn on its reviewer for
  approvals, make `auto_review.policy` from the three lists and trust the agent's folder. Codex
  shows its judge only `rm -f` and what a rule names, so cm writes a rule for each prefix of
  `look_at` to `.codex/rules/cm.rules` in that folder. Git ignores that one file. If the repository
  has a file of that name, the start fails and the file stays.

This holds for every start whose command comes from the settings: lanes, adjudication, `cm work`,
`cm review` and `cm card check`. A line without `{permissions}` runs as it is written. A line with
it and no usable file starts nothing, and the reason names the file. `cm card check` says so
before it calls the API, so no check is used up:

```text
cm: settings.toml asks for {permissions}, which come from permissions.toml in the folder above the lane table's: /home/me/.config/permissions.toml: No such file or directory (os error 2). Name the lane table with --lanes <file>
```

For every configured `codex-exec` start, including retries and lines without `{permissions}`, cm
gives the child a temporary `CODEX_HOME`. Codex reads the repository's `AGENTS.md` where present
and skips your global `AGENTS.md` and `AGENTS.override.md`. Links keep the login, its renewal
lock and the session journals in your usual Codex home. Your skills, rules and configuration
files remain available. Commands you supply by hand and operators keep their own environment.

cm defaults the child's `CODEX_SQLITE_HOME` to your usual Codex home so starts can reuse the
session index. Before removing the temporary home, cm updates paths through its sessions link
in `$CODEX_SQLITE_HOME/state_5.sqlite` so Codex can resume by ID. If you set `sqlite_home`
in Codex or use `-C` with a relative database path, Codex can put the index elsewhere.
Set `CODEX_SQLITE_HOME` to the same absolute directory so cm can find it.

`cm run --loop --check` has each installed program read the settings: the argument of the line whose
file name is `codex` or `claude`. If one doesn't take them, the check fails with the program, its
version and what it said:

```text
cm: harness codex-exec: codex (codex-cli 1.2.3) does not take the settings from permissions.toml: unknown field `auto_review.policy` (exit status: 1)
```

A run whose judge refused commands is one line in the loop's log once it has ended. The line
quotes none of them, since a command can have a secret typed on it. Read them in the launch's own
log, where Codex printed each as an item with the status `declined` and Claude in its result's
`permission_denials`. If a refusal was in the way, add a sentence to `allow` or `trusted`:

```text
cm run: lane build, card card-1: its harness refused 2 commands, printed in /srv/loop/logs/build/launch-1.log. permissions.toml is the place to allow them
```

#### Keeping instruction files current

Set `machine = "desk"` at the top of the local `settings.toml`. In the cards repository,
commit the texts and `instructions.toml` beside `permissions.toml`, one folder above the
lane table's folder. For a lane table at the repository root, put the table there too.

```toml
[[files]]
source = "guides/agent.md"
destination = "~/.codex/AGENTS.md"
machines = ["desk", "worker"]

[[files]]
source = "guides/chat.md"
destination = "/srv/logins/blue/CLAUDE.md"
machines = ["desk"]
```

Sources start at the repository root. Give each destination once per machine, as an
absolute path or under `~/` in the home of the process running cm. Use a row for each
login folder that needs a copy. The same source can serve several destinations.

Each loop pass, including a motorcade's, fetches the table and texts from the same
commit on `origin/main` before starting agents. `cm operator run` does this before
each new or resumed chat. Set `lanes` in the service user's cm `config.toml` to the
lane table in the cards checkout. With no machine selected or no table on main,
automatic updates do nothing. If the read fails, cm logs why and starts with the
files already there. This leaves each harness's choice of which files to read unchanged.

On a machine without a loop, run `cm instructions`. It uses `lanes` and `settings`
from cm's config, with the same defaults and overrides as `cm work`. Run
`cm instructions --check` to fetch and compare without installing anything. It names
each missing or different file and exits 1 if any differ. A clean check is silent.
Both commands exit 1 if files still need attention. Installing files can fetch the
rest of a shallow checkout's history. Checking leaves its depth alone.

cm makes missing folders and files. It replaces an existing file only if its exact
bytes occurred in the history of the fetched main, even at another path. A change
of line endings alone counts as an edit. cm leaves unrecognized contents in place
and names the file once in the log and on every check. Commit the edit to the source
on main or move the local file aside, then run `cm instructions` again.

### Releases every N cards

Give an asset a `[release.<name>]` table, or share a table across repositories with
`[release-each.<pattern>]`. Use lowercase letters, digits and hyphens for release names.
Each asset cuts independently when `every` cards have landed on its repository's `main`
since its newest tag.

```toml
[release-each.plugin]
repositories = "acme/plugin-*"
every = 1
workflow = "release.yml"
tag_prefix = "v"
card_prefix = "card/"
jobs = ["release / verify"]
```

On each pass the loop takes the distinct repositories in all the lanes' `repos`, ignoring
ASCII case. Use exactly one `*` in `repositories`. It must match at least one repository,
and two patterns cannot match the same one. The part the star matches, in lowercase, is
the release name and replaces `{name}` in string values throughout the table. For example,
`acme/plugin-weather` gets the row `weather`.

For a `release-each` row without a chart or a tag, cm checks for a published
version with the row's `tag_prefix` in GitHub Releases or, when configured, the
OCI `registry`. If it finds one, cm waits for the Git tag before counting.
Otherwise, once the workflow is available, cm counts eligible changes from the
start of `main`. At `every`, cm publishes `0.1.0` from the usual source, taking
`paths` into account. A listed publish run can raise that version as for any
other release. The row's `bump` or CI floor applies from the second release on.
A generated row with a chart still waits for its first release.

A handwritten row for the same repository takes its place in full, even under another
name. To hold back a deploy, give that repository its own release table and leave out
its deploy. When replacing copied rows, keep the same names to keep their journals.
Upgrade the loop before adding `release-each`. Older versions refuse the key. Run
`cm run --loop --check` with the loop's usual arguments and compare the names with the
old rows before restarting.

The standing loop starts agents first. When maintenance is due and the previous
round has finished, it starts a release round. The round keeps that pass's settings,
checks releases in order and then checks deploys. Later passes can start agents
while the round waits for GitHub.

Each round asks `gh` on `PATH` for all the tips of `main` in one GraphQL query.
It reads runs, tags and history as needed. A row that counted zero merges keeps its
last report while its tip stays the same. A missing
tip, an edit to the row or a restart prompts a full read. Releases in progress, holds, failures and
webhook retries still get a turn every round. The loop compares ready releases with the
app's pins even when every release tip is quiet.

A manual publish or tag made without moving `main` shows up at the
next full read. The loop staggers those reads over a half hour, checking each row
on the first round at or after its turn.

```toml
[release.dekopon]
repository = "dekopon-agents/dekopon"
every = 6
workflow = "release.yml"
tag_prefix = "v"
chart_tag_prefix = "chart-"       # optional, omit for a single tag
floor = "semver-floor"           # default CI artifact name; or bump = "minor", to wait for none
paths = ["!cm-ci/"]              # optional, the paths this asset is built from
jobs = ["attest", "publish-image"]
card_prefix = "card/"
also_counts = ["dependabot/cargo/"]   # optional, more branches whose merges count
webhook_file = "release-webhook"   # optional file holding a Slack incoming webhook address
tell = "failures"                # optional, post only what failed; left out, every ending
owner_cards = "/path/to/cards-checkout/folder"   # optional folder for owner cards, and to read cards from
```

Two assets in the same repository (such as `cm` and `cm-ci`) need distinct workflows,
tag prefixes (including chart prefixes) and floor names. A row with `bump` reads no floor, so
it needs no name of its own for one. The loop reports conflicts at startup. Different
repositories may reuse these values.

Before upgrading, move the old `[release]` table to `[release.<name>]` and its deploy
to `[release.<name>.deploy]`. The bare form is refused. For Dekopon use the release
and ship entries above and set `store_schema` explicitly as below. Keep names stable.
`release.json` and `deploy.json` keep entries by release name, including ones removed
from the settings. At startup the standing loop checks both files even when no release
is configured. If either uses the old single-release format, the loop names the file
and stops without changing either file.

After startup, a bad release table or an unreadable journal needed for a cut pauses
release work. The loop logs the error, keeps renewing tokens and retries on the next
pass. A damaged `deploy.json` leaves cuts running when no deploy is configured.

After each round the loop reports all configured releases and all
lanes whose own ceiling is zero. It checks requested `released` waits against
non-draft GitHub releases by default. For a row that publishes to a public
OCI registry, set `registry = "https://registry.example/v2/org/app"` in
that release table. The loop reads the repository's `tags/list` endpoint
without credentials and matches `tag_prefix` followed by the version.
A Git tag alone never establishes publication.

For `live` the loop reads the app and pods in Argo CD each round, even when
deploys are paused. All matching images must agree by digest or tag and the
workload must be healthy. The `cm-` tags in cm's repository use the version
of the reporting process. Other rows without a pod deploy offer only `released`.

When the facts API asks for pending cards, the loop checks each live row even
without waits. When the images agree on a version, the loop can report
pending cards even while the app is progressing. It walks `main` from the
running build to the tip, including merges beyond the newest tag.
It checks the row's paths and reads the pull request for a direct landing
to identify its epoch. A checked row with no pending cards sends `[]`.
A publish-only row or one the loop cannot check omits the list.

A version matches itself or a build containing its source. The loop uses a
release commit's single parent as the source when the subject starts with
`Release` and names the exact version, and the message names the parent's
full commit ID. A tagged fix must itself be included. The loop checks
ancestry through the observed tag, counting marked reverts and reverts
of reverts. An ordinary edit that undoes a change without a
`This reverts commit <SHA>` marker goes undetected.

The newest release is the newest `<tag_prefix>X.Y.Z` tag. Its source is the tag's commit when that
is on `main`'s first-parent line, otherwise the commit's parent. The loop looks for it up to 10,000
commits down. A card counts once for its commit on that line after the source: a pull request's
merge commit when the head branch starts with `card_prefix` or a prefix in `also_counts`, or a
direct landing, whose message has a `Card:` and a `Reviewed head:` line. Neither counts once a later
commit reverted it, with the line `This reverts commit <SHA>` that Git and ship write. Other commits
ride along in the release.
When configured, the chart takes the next patch of the newest chart tag.

`also_counts` names more branches whose merged pull requests count as a card's do. With
`every = 1` and `also_counts = ["dependabot/cargo/"]`, one merged Cargo update from Dependabot is
released on the next check. Left out, only cards count.

`bump = "minor"`, or `"patch"`, sets the minimum bump, from 1.0 on too. The row then reads
no floor and waits for no CI run: it cuts on the first round that finds enough merges and no release
under way, with `paths` or without. Use it where a merge queue has tested `main` already, and `main`
moves faster than its CI reports. Merges that land during a release are all in the next one. `bump`
and `floor` in one row are refused at startup, and so is any other word, `"major"` included. A row
held for a [`major` floor](#the-floor-of-a-release) goes on once it sets `bump`.

`paths` limits a row to the commits that change its files. Each entry is a path prefix, and a
leading `!` excludes it. With only exclusions every other path is selected. A renamed file counts
under both names. The loop reads each commit's files once and keeps the answer in `release.json`.
With `paths`:

- Only cards whose commit changes a selected path count. A pull request from an `also_counts` branch
  has to change one too.
- The release is cut from the newest commit that changes a selected path, not from `main`'s head.
  After a failed release, nothing more is tried until a newer commit does.
- Without `bump`, the floor is the first that a successful run uploaded on that commit or on one above it, since a
  push of several commits runs CI only on the last. While there is none, or a run on either commit
  is going or red, or that floor does not read, the row waits. It never takes the next minor
  instead. A cancelled run is not red, and gives no floor. Run again, it gives one, however late.
  Runs started by `workflow_dispatch` are not looked at.

A cm older than `paths`, `also_counts`, `bump`, `floor_workflow` or `tell` refuses settings that have it, at startup.
Upgrade the loop's cm before adding any of them.

##### The floor of a release

Without `bump` or `paths`, the loop reads the runs on `main`'s head and takes the newest successful one that uploaded
this release's `floor` artifact. `patch` and `minor` bump the newest core tag accordingly.
Before 1.0, `major` gives a minor. A floor from a run that did
not succeed counts as none. While no successful run has uploaded one and a run on the head is
still going, the round waits. With no floor the release is the next minor. From 1.0 on, a
`major` floor cuts nothing: the loop writes an owner card in `owner_cards`, a folder in a
checkout of the card files' repository on its `main`. It publishes the file under
`store/factory/cards/<epoch>/` with an explicit `disputes` destination and registers it from main with the loop grant. The release holds
until a newer core tag appears, including when `owner_cards` is missing or filing fails.
A file already at the card's path is used only when it holds the same text. A
floor whose download the forge refuses is read again next round, not taken as missing. The cut's
log line and `release.json` say where the version came from: the floor and its run, the
fallback and why, or the settings' `bump`. They also name the publish run if it raised
the version above that bump.

#### Release workflow contract

- CI runs on a commit upload the configured `floor` artifact, one JSON file such as
  `{"bump": "minor"}`. A row with `bump` needs none.
- The release workflow accepts `workflow_dispatch` inputs `sha` (the source commit),
  `version`, `chart_version` only for a chart, and `publish_commit=now`. One run makes
  the release commit and pushes the core tag and any chart tag together at that commit.
  Push both tags atomically, without force.
- Each publish run's `run-name` contains the word `publish`, the version as its first
  `X.Y.Z`, and the full 40-character source SHA. For example,
  `Release ${{ inputs.version }} publish ${{ inputs.sha }}`.
- The runs the tags start must include every job named in `jobs`, and all listed jobs
  must succeed.
- Only for deploys, the core tag's GitHub release must list the exact configured `image`
  under "Container images" with its `sha256:` digest beside or after it on the same line.

Before upgrading the loop, check that every configured workflow accepts `now`.
This repository's `dispatch-release.yml` also accepts an empty `publish_commit` for a
preview and a full commit SHA to publish only if it matches the computed commit.
Older loops need both to release their replacement. The new loop ignores previews.

Each full read lists the last 50 workflow dispatches before reading the tags. While
any publish run is still going, including one started by hand, the row waits. If a
publish names the newest core tag, the loop follows that tag's jobs until the release
ends. It takes the source from the tag as above. A chart must peel to the same commit
within 30 minutes of seeing the core tag. A failed listed job is re-run at most twice.
Any other job that did not pass is named in the notice.

The loop counts from the newest tag. If the newest publish for the selected source
ended without a tag for its version, the row waits for a new source. A successful run
can have nothing to release. The loop reports a failed run once, even if a merge
landed while it was watching that run. A retry by hand can still
release that version. A run whose version was tagged from another source neither holds
the row nor draws a failure notice. The next cut takes at least the highest version
named by a listed publish, even if the bump would give a lower one.

Each release makes at most one write per round and logs a `cm run: release:` line saying
where it stopped. The loop records a write in `release.json` before making it and waits
for the forge to show it, across restarts too. A write still unconfirmed after 30 minutes
or refused outright (an HTTP 4xx other than credentials or rate) fails the attempt.
If the tag runs list an older attempt of a re-run, the round waits. A missing chart
after the wait or a listed job still failing ends the release as failed.

A finished or failed release is logged once and posted as one line to the webhook.
`release.json` keeps the line until the webhook takes it, trying again each round.
With `tell = "failures"` only a release or deploy that
failed is posted, one that was taken back included, and the rest is only logged. A release that is
out while a job not in `jobs` failed did not fail.

The status file `<settings>.status.json` lists under `releases` each row that needs someone, with
the row's name, `release` or `deploy`, the version (`unknown` before one is chosen), what is wrong
and since when. [`cm watch`](#watch-for-operator-actions) ends with each once. A row is listed:

- as `failed` while its newest release or deploy ended failed, a deploy that was rolled back
  included, and no later version has succeeded. A later tag the loop did not cut counts
  once every job in `jobs` passed for it;
- as `stalled` when it has work to do and has stood at the same step, or on the same error, for two
  hours. A `[release]` table the loop refuses is such an error, and so is a `release.json` that
  does not read, or a `deploy.json` when a row has a deploy. Any other error in the settings, such
  as a file that is not TOML, and a lanes file that does not read are only logged: they do not
  start the two hours. A row still counting cards has nothing to do;
- as `waiting`, at once, while its deploy waits for a person to review and send its settings
  ([below](#config-a-release-needs)).

All are kept across a restart and a handoff to a newer cm.

#### Deploying each release

With `[release.<name>.deploy]` and `enabled = true`, the loop compares the newest ready
release with the pin lines on the deploy repository's `main`. Rows with the same deploy
`repository` and last entry of `argo_apps` ship together. Each sends all its lines. A row
waiting for a client or a [settings review](#config-a-release-needs) sits out. A release
with settings ships alone. The oldest ready release goes first.

One live check covers the app. A release that becomes ready during the check goes in the
next deploy. Other apps can ship meanwhile, even when they share the pin file.

```toml
[release.dekopon.deploy]
enabled = true
repository = "example-org/example-deploy"
workflow = "deploy.yml"
file = "apps/example/pins.yaml"
lines = ["appVersion: {core}", "chartVersion: {chart}", "image: {digest}"]
image = "ghcr.io/example-org/example-app:v{core}"
argo_url = "https://argo.example.net"
argo_token_file = "argo-token"
argo_header_files = ["proxy-id-header"]   # optional: each file holds one `Name: value`
argo_apps = ["example-parent", "example"]        # or ["example"] for an app without a parent
store_schema = "crates/dekopon-gatewayd/store-schema"   # optional rollback check
past = "0.123.0"                 # only after a deploy failed live: go on past this version
config_free = ["apps/example/policy/"]   # optional: config here merges without a person

[release.dekopon.deploy.client]    # optional: wait for a client that reads this release
row = "example-client"             # another [release.<name>] in these settings
document = "openapi/api.json"      # the API document that client is built from, in its repository
serves = "api/openapi.json"        # the API document this release serves, in its own
workflow = "api-document.yml"      # optional, fetch the document in the client's repository
line = "minClient: {client}"       # optional: raise the oldest accepted client

[[release.dekopon.deploy.after]]   # the live checks after Argo CD's, in order; there may be none
kind = "http"
url = "https://app.example.net/health"
header_files = ["proxy-id-header"]   # optional, as argo_header_files
pointer = "/version"
equals = "{core}"

[[release.dekopon.deploy.after]]
kind = "probe"
workflow = "probe.yml"

[[release.dekopon.deploy.after]]
kind = "turn"
url = "https://gateway.example.net/webhooks/check"
secret_file = "check-secret"
text = "deploy check: answer with one word"
```

Use `{core}` and `{chart}` for versions without their tag prefixes and `{digest}` for the
image digest. Omit `{chart}` from all templates for a release without a chart. Omit
`store_schema` to roll back without reading or comparing schema files.

When a broker fetches a Wasm provider itself, set `no_pod = true`. The loop still takes the
digest of `image` from the release notes. Keep the version and digest in the pin so a rollback
can read both back. Upgrade the loop before adding the key. Older versions refuse it.

```toml
[release.weather.deploy]
enabled = true
repository = "example-org/example-deploy"
workflow = "deploy.yml"
file = "apps/example/pins.yaml"
lines = ["weather: ghcr.io/example-org/weather:v{core}@{digest}"]
image = "ghcr.io/example-org/weather:v{core}"
no_pod = true
argo_url = "https://argo.example.net"
argo_token_file = "argo-token"
argo_apps = ["example-parent", "example"]
```

For the plugin pattern [above](#releases-every-n-cards), add one deploy table. Include
`{name}` in a pin line so the loop can tell which plugins the file names.

```toml
[release-each.plugin.deploy]
enabled = true
repository = "acme/deploy"
workflow = "deploy.yml"
file = "config/plugins.yaml"
lines = ["- source: registry.example/acme/plugin-{name}@{digest} # {core}"]
image = "registry.example/acme/plugin-{name}:{core}"
no_pod = true
argo_url = "https://argo.example.net"
argo_token_file = "argo-token"
argo_apps = ["parent", "plugins"]
```

The installation and coverage checks share one read of each file per round. A generated
row whose pin lines are absent still releases. Its deploy says `not installed`, shows
no live version and opens nothing. Add the lines on the deploy repository's `main` and
the next round deploys the newest ready release if its pins differ.
A failed read holds new deploys from the pattern until the file can be read again.

`--check` and the progress page name pins that match the pattern's lines but have no
enabled deploy row writing that line in that file. A workflow outside cm may still
move them.

Upgrade the workflow to support `ship` before upgrading the loop. The loop ignores
`branch` (including in `client`) and `render_check`. Remove them once the new loop is
running. It finishes outstanding merge runs and live checks, sends unmerged rollbacks
through `ship`, and leaves other old pull requests alone.

The keys `probe_workflow`, `check_url`, `check_secret_file` and `check_text` are refused at startup:
each is now a key of a `probe` or `turn` check in `after`. A cm older than `after` refuses the new
form too, so take the whole `deploy` table out before moving a loop from one to the other, and put
it back in the new form once the loop runs the new cm.

The workflow takes `action=ship`, `pins` (a JSON object from file to list of complete
lines), `branch` (app name and a short digest of the inputs) and `expected_head` (the
commit on `main`). It titles the run `deploy <branch> ship <expected_head>`. After the
run ends, even in failure, the loop looks for a squash on `main` with a line
`Deploy run: <run id>`. The pins it changed from its first parent belong to this deploy.
A row left out by the workflow links to the run and waits for another row to ship or
a newer release of its own.

Without a merge, a failed run waits for a new head or digest, a successful run for a
new digest. A manual rerun is followed too. The wait counts from release readiness.
A release already pinned gets a live check at the commit that put the pins on
`main` if it hasn't passed one yet. The loop never
reverts somebody else's commit. If a person puts a release back after the loop saw it
live, the row waits for its next release.

With a `client` table, a deploy opens nothing until a released client can read what it would serve.
Each round the loop takes the newest ready release of `row`, reads `document` at its tag and `serves`
at the tag it would deploy, and compares them as `cm api check` does: every route the client calls
is served, it can read every answer and the grant formats match. Until then it logs why and looks again next round, and a
newer release of either row is judged in its turn. While there is no such release, or a document
is missing or does not read, the deploy waits too. After two hours the hold is a stalled deploy. A
rollback waits for no client. With `line` too, the loop also
[raises the oldest client the app accepts](#raising-the-oldest-accepted-client).

If the comparison finds a mismatch and `client.workflow` is set, the loop dispatches that
workflow on `main` in the client's repository, with no inputs. It starts on the first round
with no runs, or when all runs have finished and the newest started more than ten minutes
ago. Each round checks GitHub again, counting every trigger even after a restart. A failed
lookup or dispatch leaves the deploy on hold and the hold line says why.

The client's `api-document.yml` proposes the API's newest document on `main`, even before a
release. It copies only the document, ignores a change to `info.version` alone and keeps one
pull request up to date. It queues that pull request when CI passes. If CI fails because the
document needs code, land both together and the next dispatch closes the pull request.

If CI can pass without uploading a floor while it waits for a matching client, set
`floor_workflow = "checks.yml"` in the release row, using the file name of the workflow that
uploads the floor. This needs `paths` and `deploy.client` and cannot go with `bump`. While the
floor is missing, the loop looks for that workflow's successful push to `main` on the source
or the first commit above it with one. It compares `serves` at the source with `document` at
the newest ready client tag. Any difference except `info.version` starts `client.workflow`
if set, at the same spacing as for a held deploy. Once they match, the loop runs the whole
push run again, once per source. The usual floor and red-run rules still apply.

If the retry fails or finishes without a floor, or the documents still differ after an hour,
the loop files one question on `disputes` through `owner_cards`. The clock and the limit of one
question apply across new commits and restarts until the row gets a floor. If filing fails,
the loop keeps trying even after a newer commit supplies a floor and the release goes ahead.
`release.json` keeps the question until filing succeeds and records the run and attempt so a
restart cannot repeat the retry.

The live check has 30 minutes of looking from the merge to pass the checks before the turns.
The loop reads the steps again each round. If time runs out, even during the last
read, it names what still waits and why, the turn it did not send or the steps that held last.

Only the time the loop spent looking counts. Time when it was stopped or the machine slept is
left out. A dropped connection, an incomplete answer, a 5xx or a spent rate limit from Argo CD
or the forge stops the clock too. An ordinary 403 or an answer that cannot be read still counts.
The wait between two rounds counts when both looked and were answered, up to `--every`.
An `http` check asks the app being deployed, so its silence counts.

1. With two names in `argo_apps`, the first is the parent. It must be Synced at the merge or
   a later commit on the first-parent line of `main` that still holds every pin line shipped
   together. If this step still waits after a minute, the loop refreshes the parent once.
   With one name the loop skips this step.
2. The last name is the deployed app. It must be Synced and Healthy and its last operation
   must have succeeded. With one name, **every Git source** must be at the merge or a later
   commit that meets step 1's pin check. A chart can live in a folder in Git.
   With a parent, one matching revision suffices and the operation must have used the new
   chart version when the release has one. In an app of several charts, the release's is the
   one whose version in the spec is the release's. A child with only chart sources shows no
   commit. Its spec and synced revision must both name the release's chart version (its core
   version for a release without a chart), and `status.sync.comparedTo` must hold the sources
   the spec names now, values included.
3. The loop reads the app's resource tree even while step 2 waits. For each row with a pod,
   every pod image from the repository that `image` names must be at the pinned digest and at
   least one pod must run it. A pod on that digest reporting unhealthy waits until ten minutes
   from its `createdAt`, then fails the deploy. An old image delays success without triggering
   that failure. Images from other repositories are ignored. Repositories are compared as
   written. With `no_pod = true` the loop skips this step for that row, including on rollback.

Then the checks in `after`, numbered on from 4. The loop fills each row’s values,
combines identical checks and leaves turns until last. Every `http` and `probe` check is read each round,
whether or not the others hold. A rollback runs the same list, filled with the restored release's
values. Each kind, what makes it `true`, and what else it can be:

- `http`: one GET of `url`, with a header from each of `header_files`, is answered 200 within 10
  seconds with JSON whose value at the JSON pointer `pointer` is `equals`. A string is compared as
  its text, any other value as its JSON (`true`, `3`). `url` and `equals` take the pin lines'
  `{core}`, `{chart}` and `{digest}`. A 200 with another value, or none there, is `false`; any other
  answer, a redirect included (it is not followed), or none, is `unknown`.
- `probe`: the newest push run of `workflow` in the deploy repository for the merge commit
  succeeded. No run yet, or one still going, is `false`; one that ended any other way fails the
  deploy at once. A read the forge refused, or did not answer, is `unknown`.
- `turn` sends a request to `url`, the gateway's check transport, signed with `x-hub-signature-256`
  by the secret in `secret_file` over `{"text": text, "timestamp": <Unix seconds>}`. Only
  `200 {"outcome":"answered"}` passes. A 400, 401, 408 or 413 fails at once. Anything else,
  including a 502, `busy`, a redirect or a lost connection, is tried again on a later round
  when the earlier checks hold. Redirects are never followed.
  Each distinct turn gets ten minutes starting with its first request. An open request counts.
  Between attempts the clock pauses while the loop is stopped or draining, or when Argo CD
  or the forge gives no answer. The next loop resumes with the time left. Only one request
  is open at a time for the deploy. A Homebrew upgrade waits until the loop has recorded
  the answer before taking over. A stopped loop can lose an answer and ask again.
  **Each retry can spend another turn.** Each row may list at most one turn and it must come last.

`deploy.json` keeps where each condition stands: its `status` (`true`, `false` or `unknown`), a
one-line `reason` and `since`, when the status last changed. The live check's are the `checks` of the
deploy in flight, and the wait for a client is `client`. A read that fails is `unknown`, never `true`.

Each deploy makes at most one write per round (a dispatch, refresh or check) and
logs a `cm run: deploy:` line. `deploy.json` in the state directory keeps the deploy in flight,
each write recorded before it is made. Each row's outcome goes to its webhook unless
`tell` leaves it out.

After a failed live check the loop sends one `ship` with `rollback=true`, `revert` set
to the full squash commit and `pins` set to the complete lines its parent held. This
puts the settings back too. The loop checks the rollback live. It skips rollback

- when somebody else landed the pins.
- when `main` no longer holds the failed release's pin lines (the probe workflow reverted them,
  or a person did). The live check runs on the commit that put the current pins there.
- when `store_schema` is set and the two releases declare different schemas in that file in the
  release repository at each core tag (a tag without the file, or with a blank one, declares
  none). A release refuses a newer store at start, so a rollback would stop both. The failed
  release stays up, and an owner card in `owner_cards` names it, the failed step and the schema
  move. The line goes out at once; the card is filed after it, tried again each round until it is.
  The next release waits for `past`, below, and not for the card.

A rollback that fails needs the owner's attention. After a live failure the whole app
waits until one of the rows in that deploy sets `enabled = false` or names its failed
version without the tag prefix.

```toml
[release.dekopon.deploy]
past = "0.123.0"
```

The version named in `past` stays out. The other rows can ship again on the next round.
Releases continue to be cut while the app waits. A failed raise does not hold the app.

##### Raising the oldest accepted client

An app can refuse clients older than a version its pin file names. With `line` in the
`client` table, the loop sends the row's complete pins in a deploy of its own, changing
only that line. Use `{client}` for the version.

A release's own deploy never touches the line, so leave it out of `lines`. The loop is a client of
the app too: raised before the loop runs that client, the line would have the app refuse the loop
itself. So this only means something when `row` releases the cm the loop runs.

`{client}` is the oldest release of `row` that reads the deployed release's document, as does every
release after it, compared as above. Every tag of the row that has a GitHub release counts, one cut
by hand too. When the newest release cannot read the document there is no value, and nothing
happens. The raise ships when all of these hold:

- no deploy of this row is in flight, its newest ready release was deployed, and the newest deploy
  passed its live check. `deploy.json` records that since cm has this raise: a release deployed by
  an older cm counts as not passed, so the first raise comes after the next release;
- `main`'s pin file still holds that release's pin lines, and exactly one line like `line`, with an
  older version. The line never goes down;
- the loop first ran `{client}` or newer at least six hours ago and nothing older since, so the
  agents it started on an older version have finished. `deploy.json` keeps the time under `ran`
  while the row has a `client` table. A restart or a handoff to a newer cm does not start it again,
  and time on a newer cm counts for an older one the loop goes back to.

Until then the wait for a raise never counts as a stalled deploy. A raise goes through
the same workflow and live check. Argo CD must compare the app with its new settings.

When its live check fails, the line its merge replaced goes back the same way, with `rollback =
true`. When `main` no longer holds the raised line, nothing is put back. A raise that failed is not
tried again until `{client}` changes. `deploy.json` keeps raises under `raised`, by client version,
apart from the releases in `ended`, and the status file lists a failed one with the client's version,
beside a failed deploy when there is one.
A release that becomes ready during a raise is deployed once the raise ended.

##### Config a release needs

A card whose change needs config in the deploy repository, such as a grant for a new command, says so
with one line in its file's body, naming a branch of that repository:

```text
Deploy config: config/new-command
```

Before it sends a deploy, the loop finds the cards that landed after the release the pin file on
`main` names, up to the release it deploys, reverted ones left out. So a release that was never
deployed leaves no config behind. A merge that counts only by `also_counts` is no card's. The loop
fetches the card files' repository and reads each card's file on its `main`: `<card>.md` in the folder beside `owner_cards` named as the epoch in the card's branch
(`<card_prefix><epoch>/<card>`), else in `owner_cards` itself. A branch that isn't there, a card file
that cannot be read, or a pin file with no one line that names a release holds the deploy with nothing
opened. The log line names each card it waits for, and the loop looks again next pass. After two hours
the hold is a stalled deploy. Without `owner_cards` the loop reads no card, and logs that.

For every branch the loop reads its full commit and checks all paths changed since
the branch split from `main`. A rename counts under both names. A change still counts
if `main` now has the same content. Remove any change to an app pin file from the
branch, even if `config_free` covers it.

If every path starts with a prefix in `config_free`, the loop sends `config` as a JSON
list of those exact commits in card order. Otherwise, or if the file list may be
incomplete, the row is `waiting` immediately. With no prefixes every change needs review.
`cm watch` wakes the operator once with the files and the complete `gh workflow run`
command. The owner's page shows the wait and its start time through deployment.

Review the changes at those commits. If they change what an agent other than the
operator's own may do, send the change and command to the owner for a decision
through their review lane (for example, `owner-review`). Whoever approves runs the
command as printed. The loop recognises its title and follows the merge, live check
and any rollback as for an automatic ship.

### Spend

`cm spend` reads the runs of every epoch with a token folder on this machine and adds
unsent runs from the local outbox. It reads them all with one `read` token, that of the
epoch the command runs in, so an epoch whose own tokens have run out still counts. A folder
the API knows no epoch by adds nothing, and with no token folder at all the report is the
outbox alone. It counts each run ID once, even if the API stored
a run and the reply was lost. It shows how many runs came from each source, known
list prices in US dollars since the last reset, and how many costs were unknown.
The breakdowns by model, lane and card (epoch/card) are in descending order of cost.
Use `cm spend --json` for unrounded amounts. A failed API read stops the report and names
the epoch.

Set `spend_limit_usd = 5000` under `[run]` in the runner settings to have
`cm run --loop` hold all new starts, including ship, adjudication and preceptors, at $5,000.
The limit is optional and accepts any finite non-negative dollar amount. At the start
of each pass the loop reads the local outbox and checks its own epoch's stage totals
with its `read` token. The first page carries totals for every page. With the same token
the loop checks each other epoch when it first sees its token folder, after a reset
and once an hour. A late run from another machine in one of those epochs can take up
to an hour to count. Restarting the loop or running `cm spend` reads every epoch afresh.
Before each start and before filing stalls, the loop adds any new lines in the local
outbox to the total. A local run still counts after delivery until the loop reads that
epoch again. A run sent during the API read or one with a lost receipt can count twice
until the loop has both the receipt and a fresh total.
In-flight starts and agents finish, so the recorded total can go over the limit.
Unknown costs do not count. If a file read fails or an epoch's total is still unreadable
after retries, all starts wait for the next pass. The loop skips stall filing during either hold.

Run `cm spend reset` and type `reset` on a terminal to start counting from zero.
The command saves the current Unix time in `spend.reset` on this machine without
erasing any records. Runs ending in that second or later count toward the new
total, including runs from other machines. For an older byte offset, cm uses the
end time of the first line at or after that offset for both sources. Until such
a line exists, it uses the reset file's modification time.
The loop checks again on the next pass. The limit does not apply to `cm run --once`
or manual `cm work`.

When a card run, adjudication or standalone review ends, cm appends one JSON line to
`$XDG_STATE_HOME/cm/spend.jsonl`
(default `~/.local/state/cm/spend.jsonl`). Each line records the end time in Unix
seconds, epoch, card, lane, launch, harness, model, effort, `session_id`, last usage and
`cost_usd`. Missing values are `null`. An explicit command supplies only the program name
for the harness. A retry that runs the harness again adds another line. Resending a
report adds none. If `cm work` is killed, the run can be missing. A standalone review has
no card, generation or pins. Its `card` is `review.<owner>.<name>.<first 12 of the head>`,
and older lines named `review:<owner>/<name>@<head>` are read and sent under that name.

The API run ID and the outbox line's `delivery.id` match the `attempt` in
`cm spend attempts --json`. If cm could not record the start, it generates a
fresh run ID. The line also keeps the packet hash, pins, client version and
the harness's own JSON in `record`. For Claude this is the
whole last line that supplied usage, which can include the result text.
`session_id` names the transcript, `<session_id>.jsonl` under `projects/` in the
agent's Claude profile. With `stream-json` it can be available even if the run
stops before the result. For Codex, when `thread.started` is
present, `record` is an array with that event followed by the last usage event
if any, and `session_id` is the thread ID.

The line's `shape` says what cm observed by the end of the run. The API stores it with the run:

- `wall_ms` is how long the command ran, with the seconds of grace if cm stopped it.
- `packet_bytes` is the size of the packet. `added_bytes` is the number of bytes cm planned
  to append to it on stdin, such as a pull request's diff and files. Zero means no addition.
- For a nonzero `added_bytes`, `added_write` is `complete` if the pipe accepted the packet
  and the entire addition, `failed` if the write returned an error, or `unknown` if cm
  had no result when supervision ended. A positive count on an older run without
  `added_write` also means the outcome is unknown. Even a complete write says nothing
  about how much the worker read.
- `model_calls` counts Claude's different reply IDs, or the different running token totals in
  the Codex thread's journal.
- `tool_calls` counts calls by tool name for Claude and by item type for Codex, which needs
  `exec --json`.
- `read_commands` counts shell commands in which `cat`, `sed`, `head`, `tail`, `nl`, `rg` or
  `grep` was given a file of the worktree. A file is one that is there when the run ends.
  Names only a shell can work out, such as `*.rs` or `$file`, are passed over.
  `read_commands_output_bytes` is all those commands printed, not the size of the files.
- `read_calls` and `read_calls_output_bytes` are the same for every call of Claude's `Read`
  tool. Codex has none.
- `files_read` counts the different files of the worktree both kinds of read named, and
  `read_paths` lists the first 500 of them.
- `refused` counts the calls the harness's own judge refused: Codex's items with the status
  `declined`, and Claude's `permission_denials`.
- `left_out` gives the reason for each of `model_calls`, `tool_calls`, `reads` and `refused` that cm
  could not see. If a read has no recorded output, as when the run was cut during it, the
  total that would hold it is left out too. A missing count is never written as 0.

Claude's counts come from the session's transcript and those of its subagents, in
`<session_id>/subagents/` beside it. If a run was cut before it named its session, cm takes the
worktree's only transcript, if it was written during the run. Lines a resumed session wrote
before the run are not counted. Lines from an older cm have no `shape`.

cm sends the run to the API after appending it. `spend.delivery` beside the outbox
keeps acknowledgements. A failed send leaves the run for the next loop pass or
`cm spend`, which retry outstanding sends in file order. A request over the API's
1 MiB limit stays whole and counted locally. Later runs can still go through. A run
whose epoch has no token folder here stays unsent, and only its count says so.
For a card or standalone review, cm sends with the lane's work token. For adjudication,
it uses the session token. A captured run goes with an admin token ([below](#runs-cm-does-not-start)).
On retry a missing lane file leaves the run slot to send usage for starts it recorded.
After session cleanup a configured loop signs a five-minute grant just for delivery
in its epoch, `run:record-decision:epoch` for decisions or `run:record:lane` for forecasts.
A forecast session has separate recording and sealing grants. To retry a decision with
`cm spend push` outside the loop, issue a short capture grant to the adjudicate slot
in the folder used for that push.

```sh
cm --epoch demo token mint --key signing.pem --slot adjudicate --template run:record-decision:epoch --for 5m
cm spend push
```

After upgrading, run `cm spend push` once to import older lines. Compare the
stored and unsent counts with the old line count. Old lines have no harness JSON.
If an old cost is unknown and the model now has a price, cm uses it at import.
Use `cm spend push --settings <file>` to select the runner settings explicitly.
The first import fixes that price and version for retries. A second push skips
acknowledged lines. Each line goes with its own epoch's token, so renew a finished
epoch's tokens first with `cm --epoch <epoch> token renew --key <file> --lanes lanes.toml`.
Keep the file in order because the ID of an old run includes
its byte position.

Claude supplies `total_cost_usd` alongside usage. Codex needs `exec --json` and a
`[prices]` entry in the runner's `settings.toml` for the exact model name. These
example rates are US dollars per million tokens.

```toml
[prices]
"example-model" = { input = 2, cached_input = 0.5, cache_write = 3, output = 8 }
```

Codex includes cache hits and writes in its input count. cm subtracts both before
applying the input rate and prices hits, writes and output at their own rates.
If hits and writes together exceed input, or usage or a price is missing, the cost
is unknown. Claude reports uncached input separately. The file keeps each harness's
original input count. Changing prices affects future launches only. The loop starts no lane
whose kit names a model without a row, but a Claude run's cost is still the one Claude reports.

### Runs cm does not start

`cm capture` records a harness run that no claim, review or loop started, under a stage and a
card you name. The card need not exist. It has two forms:

```sh
cm capture --stage second-opinion --card topic -- codex exec --json -o verdict.md - < question.md
cm capture --stage operator --card operator ~/.claude/projects/<folder>/<session-id>.jsonl
```

After `--`, cm runs the command in the current folder with cm's standard input and passes its
standard output through unchanged. It adds nothing to the command but the options that send a
trace, and needs no `.cm/` folder. It exits as the command did (128 plus the number for a signal),
even if the run could not be sent or kept. On SIGINT or SIGTERM it stops the command, records the
run and exits. Another signal ends only the wait for the API: the run is in the outbox by then.
Processes the command leaves behind are ended with it.

- Counts need JSON output: `--json` for `codex exec`, `--output-format json` or `stream-json` for
  `claude -p`.
- The model and effort are those the harness reported: Codex's from its journal, Claude's from its
  output, which names no effort, and no single model when a second one ran beside it.
- Claude prints its cost. Codex's comes from `[prices]` in the runner settings, chosen as `cm spend
  push` chooses them.
- A resumed Codex thread prints a total that includes its earlier turns, so that run has no counts.
- Its `shape` is as an agent's, with the current folder in place of the worktree and without
  `packet_bytes`, `added_bytes` or `added_write`, since cm gave it no packet. An imported session has none.

What is missing is sent empty, and cm says so on standard error. There is no `cm spend attempts`
row.

With a file, cm imports a finished Claude Code session: the usage of its replies and its subagents'
(`<session-id>/subagents` beside the file), each reply counted once, as one run for each model. Its
harness is `claude` and its effort is empty. The run ends at that model's last reply. `record` is a
summary with no text: `partial`, the model's `replies` and `usage`, and the session's `turns`
(messages it was given, tool results aside), `first` and `last` in Unix seconds. `partial` is true
because the file misses compaction and Claude Code's side calls. The cost comes from `[prices]`, or
is unknown.

Import a session once it has ended. The run IDs come from the session and the model, so importing
it again adds nothing. One that has changed since, or is sent under another stage, card or cost,
keeps its first import, and the import says `imported before`. When a waiting line is what meets the
earlier import, the `cm capture` or `cm spend push` that sends it says so, and the push counts it as
`imported_before`, not as stored. A subagent's own file is refused: its session's import counts it.

A captured run goes only with its epoch's `admin` token. Without one, or with one that has ended,
it waits in the outbox and cm says so. The loop and `cm spend` leave it there. The next `cm capture`
or `cm spend push` with the token sends it:

```sh
cm token mint --key <file> --template run:record:all --slot admin --for 10m
```

A captured run counts in `cm spend` and, with its cost, toward `spend_limit_usd`, which one long
session can move noticeably. A cm older than `cm capture` cannot read an outbox line without a
launch, and a loop with a spend limit then holds every start. So first use `cm capture` once every
loop on the machine runs a release that has it.

### Reconciling harness attempts

Run `cm spend attempts` to list local card, adjudication, review and draft-check starts
across all epochs, including starts before a spend reset. Each invocation gets a
fresh ID before spawn. An agent retrying after a refusal points to its previous ID
in `retry_of`. Adjudication retries share the yield's opening event when known.
Drafts carry a check ID without a launch.

- `running` means the writer still holds the start open for completion.
- `interrupted` means the writer is gone and there is no receipt. The child may
  or may not have started.
- `held` means draft authorization expired during setup and the judge never ran.
- `spawn_failed` means CM could not start the child.
- `terminal` records how supervision ended, including exit, signal, cancellation
  or cutoff. It does not imply the server received a report.

`cm spend attempts --json` returns one row per start with the available identities,
generation, pins and SHA-256 of the packet. `added_bytes` counts the bytes cm planned to
append after the packet at attempt start, 0 for none and null in a record from before cm
kept the count. The run's `shape` records how the write ended.
Compare `requested` with
`evidence.model` and `evidence.effort`. For Codex, CM checks the reported thread's
journal under `$CODEX_HOME/sessions` (default `~/.codex/sessions`) for the named
turn or the only unambiguous turn. Unknown or conflicting fields stay null.
CM never takes tokens from the journal's cumulative counters. If the journal shows an earlier turn
or the turn is ambiguous, CM also leaves the terminal token total unresolved.
Claude's `usage.reasoning_output_tokens` is the reported aggregate thinking count.
The separate `model_usage` map breaks down contributions.
Count `usage` and `total_cost_usd` once per attempt, without adding the breakdown.
Claude's attempt keeps the top-level `usage`, which can omit earlier replies and
subagents. The run sums the final result's `modelUsage` when the breakdown is
nonempty and complete, so its token counts can be higher.

The private files in `$XDG_STATE_HOME/cm/attempts/` keep metadata only. CM keeps
the first receipt and warns on conflicting repeats. Capture errors produce a
diagnostic and can leave gaps. These records do not affect spend limits or API
reports.

### Watch for operator actions

`cm watch` polls immediately and every 60 seconds. It prints one line and exits
successfully on the first new condition. Use `--json` for one object with `epoch`,
`kind` and the details of that condition.

```sh
cm watch --loop first/settings.toml --loop second/settings.toml --log actions.log
```

Repeat `--epoch <name>` to select epochs. Omit it to watch every epoch with a
read token, regardless of the configured default. Give each local loop its own
settings file and pass it with `--loop`. Each pass of `cm run --loop` replaces
`<settings>.status.json` beside that file. Wait for the first pass before watching.
Without `--loop`, the watch has no local holds, runner ages or running sessions to consult.

- A listed yield wakes only when its age exceeds `--yield-grace` (1800 seconds)
  and no watched loop is adjudicating that opening of the yield. This includes
  round caps on `disputes`.
- Other planned cards on `disputes`, including escalations, wake immediately.
  Work filed by `triage` or `plan` goes to the log once instead.
- A loop wakes when its last successful demand read is older than `--stale`
  (900 seconds). Until the first success, time runs from the loop's first pass.
  A loop that waits for a motorcade reads no demand and says so each minute, which
  counts as a read.
  Each loop also reports its spend limit and each account with two failed
  gauge reads. A confirmed
  sign-out wakes separately with `kind=signed_out`, the account and the command
  to run on this host. Only a positive login status clears it. The watch uses
  these reports without checking gauges itself.
- At `--stale` seconds, `kind=blocked` names a card the loop keeps selecting but
  cannot start, or a live check or ship gate retrying one operation or waiting for
  its acceptance receipt. The line gives the lane, step, first observation in UTC,
  reason and, for a gate worker, expected head. A failed read says nothing about
  whether checks passed. Time waiting for a turn, capacity, admission, CI, a
  machine, a manual merge or the merge queue does not count.
- Three consecutive setup failures on a model lane wake the watch with `kind=setup_hold`,
  the lane and the latest reason. This includes reviews and preflights where no command ran.
  Check the harness error in the launch log. The loop retries automatically.
- A loop's release or deploy that failed, has stood still for two hours, or waits for
  a person to merge its pull request wakes once with `kind=release`, the row, the
  version and the step, error or files.
- Five consecutive failed API calls across epochs wake with the last error.
  The watch reports that outage once. It can report another after a successful
  poll of any epoch involved in those five failures.

`--log` appends ships and a heartbeat every `--heartbeat` seconds (10800 by
default). Neither ends the watch. Run the command again after a wake. It keeps
the conditions already reported and the ship cursor beside the token folder
in `<token-folder>.watch.json`. A condition can wake again once it clears.

### The owner's page

The API serves a page of its own at `/progress`, such as `https://cm.example.test/progress`: how
far each epoch is, what waits for a person, and where the releases stand. It opens with the secret
that `cm connector add progress --for 90d` writes, from any device.

The status file and the API show the last complete release round. Each row keeps the
time the loop saw it in that state, even when a later row took a long time to read.
`cm run --loop` tells the API with its `run` token (`PUT /v1/epochs/{epoch}/loop`).
For each release row, including those from `release-each`, it sends:

- the newest version tagged, and the live one if the row deploys;
- what it stands at and since when: what the status file's `releases` says of it, else the step of
  its deploy, else that of its release;
- whether the status file's `releases` lists it, so whether it needs somebody.

The page also shows pin warnings and the ship gates that wait for a machine, as `cm why` shows
them. The loop sends an update when something changed, and otherwise every ten minutes,
behind a motorcade too, so that the page can
tell a quiet loop from a dead one. An API that restarted hears it again within ten minutes. A send
that fails is one line in the log, holds up nothing, and is made again on the next pass.
A repository motorcade sends the updates while it owns the passes.
A whole-epoch motorcade and `cm run --once` send nothing.

### Work per card

`cm card work --card X` shows the card total and a breakdown by preflight,
build, review, merge and bug triage. Omit `--card` to compare shipped work cards
in the selected epoch, highest known cost first, with a median for each numeric
column. Both forms accept `--json`. They use that epoch's runs in the API and the outbox,
including runs before a reset, and `gh pr view` for pull requests. The source counts
cover the runs charged to the displayed cards.

Each run contributes its recorded output tokens and list price. The unpriced
count accompanies the known dollar subtotal. If there are no known prices, the
cost is unknown (`null` in JSON). Medians skip missing values.

Worked minutes sum claim-to-report intervals for launches with recorded runs.
Retries count as separate runs but share the interval. With no closing event,
the last recorded run end is used. Elapsed minutes span the first claim through
the pull request's merge, including waiting. Lines changed are additions plus
deletions. Review returns count review verdicts requesting a fix. If another
card submitted the same pull request first, its name appears beside the total
so you can look up its work separately.

### A child card's file

`cm child` registers a card under a bug or carding card's claim. Without `--at` it publishes the
card's file itself, so the builder commits and pushes nothing:

```sh
cm child --worktree . --launch "$launch" --on build --front --follows topic --file cards/rain/topic-2.md
```

cm reads the file once, commits those bytes alone on the fetched tip of origin's main, pushes
without force, and registers the child at that commit. The checkout the file is in may be
detached or a second clone. It does not move, and nothing else changed in it is published. If main
moved, cm pushes once more. If it moved again, nothing is registered: run the command again.

Before anything is pushed, a stopped line's stop card included, cm refuses a file that is not
`<cards folder>/<epoch>/<id>.md` in a folder origin's main already holds, and one whose header
lacks `name`, `title`, `classes`, `repo` or `relies_on` or gives another card's `name`. `cm child`
and `cm card create` both refuse a file whose first body line starting `Importance:` gives none of
`must hold`, `should work`, `cheap guard` and `curiosity`. No such line means `should work`, and
only the owner gives `must hold`.

If the push lands and the registration doesn't, cm prints the commit. Run the command again with
`--at <commit>` if the file is right. If it isn't, write the corrected card under a new id, since
a file on main is never edited. `--at` registers any file a commit on origin's main holds,
checking its line options and `Importance:` too. If pushing the file yourself, use
`git commit --trailer 'Cm-Registration: explicit'` for the first commit and every
correction so the loop leaves the child for its claim.

### When a card line stops

A card line is every version of one piece of work. The API keeps it from what each registration
says, never from a card's name. On a work lane, `cm card create` starts a new line by
default. For another try, give `--follows <card>` or write `follows = "topic"` in the header
so the line's failed builds count. If both are given they must agree. For `cm child`, give a
predecessor or say `--new-line` explicitly.

```sh
cm card create --lane build --file cards/topic.md
cm card create --lane build --follows topic --file cards/topic-2.md
```

cm refuses a predecessor together with `--new-line` before pushing. A card on `disputes`
or `mac` is no version of a line and takes neither. The card of `cm decide replace` follows the card its
yield is filed on.

`cm card show --card <card> --line` prints the line of any of its cards without filing anything.
This line has one failed build.

```text
v1 topic build cancelled; preflight, topic~bug~1: fizzle: the file it edits is generated
v2 topic-2 build cancelled; round cap, topic-2~bug~1: Round three said fix.
A build counts when it runs out of review rounds. Preflight returns do not count.
failed builds since the line began: 1
```

Each version shows every refusal with its bug card and reason. Here only the round cap on
`topic-2` counts. The count restarts when a version ships, when the owner's answer is noted
on a version, or at the filing of a stop card the owner has since answered, whichever is latest.
With `--json`, `show --line` prints the API's read. The line of an epoch whose events were
pruned is unavailable.

From the checkout holding the cards, an operator can ask the owner before drafting another
version. Any work version on the line will do.

```sh
cm card stop --card topic-2
```

The `read` token gets the history. On the example above, `stop` prints the same rows and
count and writes nothing. At two failed builds it names the question already waiting or
uses Git to publish the question alone to `origin/main` and the `run` token to register it
on `disputes`. If registration is unconfirmed, cm names the queued question and reports
the cause. Repeat the command to reuse the file. After an upgrade, cm also reuses a
question that exactly matches the previous wording for the same line history, restart,
count, repo and ID. It leaves the original text, checkout and work versions unchanged.

Before `cm card create` or `cm child` registers a card that follows another, it checks the
same count. Below two it goes on, and prints the owner's answer if the count
restarts from one. At two it refuses the new version and prints the line. Unless a stop
card is already waiting, cm publishes `store/factory/cards/<epoch>/<line>-stopped.md` on main
with `lane = "disputes"`. A child queues it for the loop. A planner with run access can
register it immediately. Like a release question it stays visible to the scan, without
the explicit filing trailer. The runner sends `{"lane":"disputes"}` to the card's
`/register` operation. It reports the question filed only when the create event matches
the destination and file hash, even if another runner took the name. A failure leaves
the refusal in place and says what went wrong.

A card on `disputes` named `<line>-stopped` or `<line>-stopped-<n>` with the class `owner-question`
is the line's stop card whatever its title, so one filed by hand counts. cm reads the class from
the card's file at its pin, so `cm card show --line` counts past an answered stop card only in the
checkout that holds the card files. When it can't count, there or on a failed read, it prints the
versions, then fails and says why.

The owner's answer restarts the count in one of two ways. Where a stop card waits, ship it with
the `cm answer` command the refusal prints. Only builds that failed after the question was
filed still count. An answer given any other way goes on the version that failed, with the
admin token:

```sh
cm card note --card topic-2 --answer "$commit" --note "keep the first half and try once more"
```

`--answer` is the full id of the commit that holds the answer, and `--note` the owner's words. Use
it for the owner's own answer only. A card on `disputes` or `mac` is refused.

`cm card cancel` and `cm card bug` read first and send nothing when they would end work in
progress. A cancel is refused when the card, or with `--dependents cancel` a card that waits on
it, is working, submitted, or planned with an earlier submission; a bug, which closes the open
claims on its card and the card's gates, when either is working. The refusal prints the
`cm force` command that ends it.

Before enqueueing a pull request or pushing a direct landing, ship marks the work card.
If the API cannot confirm the mark, ship stops. The mark stays through a merge or direct
landing until the card ships. Ship clears it after confirming a drop or a revert on main.

A cancel (including each card under `--dependents cancel`) or a bug's `replace` checks the
submitted pull request with `gh`. If the API refuses because of the mark, cm checks ship's
notes and the forge, removes only ship's own queue entry and reads the pull request again.
It leaves the pull request open. Once it can confirm the change is off the queue and main,
or reverted on main, cm clears the mark and retries. Force uses `card:force:all` in admin. A mark also needs
`landing:clear:all` in plan, or the bug claim for a submitted result. On unmarked work, cm checks each distinct submitted pull
request once. A failed read prints a warning and the command proceeds.

A busy ship gate or an inconclusive read leaves the mark in place. To stop a live shipment,
use the admin token to release the gate named in the refusal. Retry the original command
immediately, before ship claims the gate again. Releasing the gate alone leaves the entry
in the queue.

```sh
cm force --card topic~ship~1 release --reason "Stop shipment of topic"
cm force --card topic cancel --dependents keep --reason "No longer needed"
```

If the code has landed, cm names the commit and stops. A bug can still resume the work,
or an administrator can force shipment. After reverting a change by hand, verify the revert
on main and confirm the pull request is out of the queue. If an enqueue went unanswered,
verify that it never took effect. An empty queue alone cannot tell you that. Once nothing
is pending and no change remains on main, clear the mark with a reason (read and plan
tokens). This command records your check without contacting the forge.

```sh
cm card clear-landing --card topic --reason "Reverted on main in 123abcd"
```

A stopped card goes on by force, with the admin token and a reason:

- `cm force --card <card> resume --reason "…"` sends it back to its builder for another round.
- `cm force --card <card> continue --reason "…"` sends its last submission in again as it
  stands, with an accept supplied for each review that refused it.

### Traces

Set `OTEL_EXPORTER_OTLP_ENDPOINT` or `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` to turn on OTLP
traces. The traces-specific setting takes precedence. The default protocol is HTTP/protobuf.
Set `OTEL_EXPORTER_OTLP_PROTOCOL` or `OTEL_EXPORTER_OTLP_TRACES_PROTOCOL` to select
`http/protobuf`, `http/json`, or `grpc`. A general HTTP endpoint gets `/v1/traces` appended.

When neither endpoint variable is set, `cm run --loop` uses the exact trace URL in its runner
settings. Only an endpoint from the environment uses `OTEL_EXPORTER_OTLP_HEADERS` or
`OTEL_EXPORTER_OTLP_TRACES_HEADERS`. A settings endpoint uses only its optional headers file.

```toml
[telemetry]
traces_endpoint = "https://collector.example/v1/traces"
headers_file = "otlp-headers"   # optional; relative to the settings file
```

The headers file holds one `Name=value` header per line and its mode must be at most 0600.
cm skips blank lines, trims whitespace around the name and value, and keeps the last value
for each name (case insensitive). Everything after the first `=` is part of the value.
A bad line or a wider mode stops the loop at startup. The error names the file and each
bad line without printing values. The loop reads `[telemetry]` at startup and at a handoff.
Agents receive the endpoint and file path and read the file again. If it has become
unusable, the agent reports the error and continues without traces.

When an export of cm's own spans fails, in the loop or in an agent it started, the loop's log
says so once, by its next pass. When one succeeds after that, it says how many failed:

```text
cm run: traces don't arrive at https://collector.example/v1/traces: Operation failed: 503 Service Unavailable
cm run: traces arrive at https://collector.example/v1/traces again, 3 exports failed in between
```

The address is printed without its query. The loop forgets an outage when it restarts, so it can
say one again. The spans cm passes on for a harness don't count.

Search `cm.work_card` for a work card across loops. A child keeps its full work
ID. For example, the build of `parent~child` and its gate `parent~child~review~1`
both carry `cm.work_card=parent~child`. Each launch span records the full claimed piece in
`cm.card` alongside `cm.epoch`, `cm.lane` and `cm.launch_id`. The start and claim
also carry `cm.requested_card` when the caller named a card.
The agent exports the original `cm.start` interval and `cm.claim` once the API
identifies the piece. Without a known claim, cm omits both spans.
The resource names the sender as `cm`, `cm-worker-codex` or
`cm-worker-claude`. Its `service.version` identifies the cm build sending the spans.

A command run by `cm capture` has a `cm.capture` span, whose `cm.launch_id` is its run's ID.
Each harness attempt has a `cm.worker` span with `cm.outcome`. Failures set error
status and `error.type` without including the agent's response. An agent can fail
with `preparation_failed` and still release the claim successfully. A failed send
sets `report_failed` on the report span. Configured agents
record `cm.harness`, `gen_ai.request.model` and `cm.effort`. When known, `gen_ai.usage.*` records
input, cache reads, cache writes and output, and `cm.cost_usd` uses the same cost as
`cm spend`. `cm.session_id` is the session on the spend line, left out when there is none.
The counts of the line's `shape` are under `cm.shape.*` on the span of the run, such as
`cm.shape.model_calls` and `cm.shape.tool_calls.<name>`, without the paths or the reasons.
Follow the report in `cm.submit`, `cm.ask`, `cm.verdict`, `cm.bug_result`
or `cm.release`. Submissions include `cm.commit` and, for pull requests, `cm.pull`.
A saved report keeps the original agent account for `cm work --resend`.

On Linux, each `cm.worker` span, including a standalone review, records
`cm.disk.read_bytes` and `cm.disk.write_bytes` for that attempt. These are the changes
in cm's storage I/O counters, including children it waited for. A detached server's
work is left out. Overlapping attempts in one process share its counters.

Each pass of the standing loop or a repository motorcade has a `cm.pass` span with `cm.epoch`, even when it
starts nothing. Its reads belong to that pass. Each launch keeps its own trace
or continues the trace the loop inherited. `cm run --once` and a whole-epoch motorcade
export API calls without a `cm.pass`.

On Linux, `cm run --loop` also sends a `cm.host` span at startup and every minute,
even while a pass is stuck. Look for one-minute load (`cm.load1`), available memory
(`cm.memory.available_bytes`) and pressure percentages such as
`cm.pressure.io.some.avg60` and `cm.pressure.io.full.avg60` for I/O, CPU and memory.
For the state folder's filesystem, `cm.disk.free_bytes` and `cm.disk.total_bytes`
give its free space and size. From the second reading of the same device, the span
also gives `cm.disk.read_bytes`, `cm.disk.write_bytes`, average request wait
(`cm.disk.wait_ms`) and average queue length (`cm.disk.queue`) since the previous
sample. Missing counters are left out.

Each call to the cm API, including each retry, has its own `cm.api` span under the
span making the call. It lasts through the response body and records the method,
route pattern (`http.route`), response status and body size. A failed request or
body read records the kind of error. The request carries the `traceparent` of
`cm.api` and its `tracestate` if present. `cm work --resend` continues the trace
its report was first sent in.

Without a collector, cm forwards a valid `TRACEPARENT` and any `TRACESTATE` from
its environment to the API without creating spans. Set `OTEL_TRACES_EXPORTER=none`
or `OTEL_SDK_DISABLED=true` to disable both tracing and forwarding. No other service
gets these headers. When sending them, cm stops at a redirect to another origin
and reports its status as the error.

For a traced `cm claim`, cm saves the launch ID and card kind under the epoch's local
state directory in `trace-launches`, keyed by a hash of the API address, lane and claim ID.
Hand reports recover them across processes and retries and get the card from the receipt or a
`claim_closed` refusal. On another machine or without that record, pass `--launch <id>`
alongside `--lane` and `--claim`. When the kind is unknown, cm infers the work ID
from trailing `~gate~number` and `~bug~number` suffixes. Reports without a known
launch or card still run but omit the report span.

For each traced Codex or Claude Code launch, cm starts a temporary loopback relay
and passes the agent the trace context of `cm.worker`. Only cm knows the runner's
collector URL and headers. The relay accepts trace batches up to 4 MiB, replaces
agent resources with the runner's resource attributes and launch labels, and applies
those labels to every span. Other span attributes are preserved. The relay builds a
fresh request with the runner's headers and follows no redirects. This also applies to
`cm work` with a configured harness. An unknown command supplied explicitly receives
no relay.

For Codex the relay keeps the run (`codex.exec`), each turn (`run_turn`), each
sampling request (`try_run_sampling_request`), each automatic context compaction
(`run_auto_compact`) and each tool call (`dispatch_tool_call_with_state`).
Sampling requests include the token counts from the end of the stream and
`codex.sampling.duration_ns` for the time spent sampling, since the request can
also wait for tools. Compaction spans give the duration, reason and phase.
Codex reports no separate token counts for them.

The relay drops all other Codex spans. It looks for the nearest kept parent in
the current and previous batches, falling back to `cm.worker` without waiting.
Claude Code keeps all spans.

Codex receives per-launch overrides for all three exporters and the header helper.
cm checks the user config and selected profile for a gRPC trace exporter so the
override matches its type. Other Codex launches use HTTP/JSON. User span labels
remain alongside cm's labels. Claude Code receives the relay as its default OTLP
endpoint so managed settings can select a different collector. Neither harness
inherits the runner's exporter settings, even when tracing is disabled or invalid.
cm does not edit either harness's configuration.

Company settings can send Claude Code's own telemetry elsewhere, and cm leaves that alone.
To see a Claude agent's replies and tool calls in its card's trace anyway, set its
harness in the runner's `settings.toml` to print its messages as they happen:

```toml
[harnesses]
claude-print = ["claude", "-p", "--model", "{model}", "--effort", "{effort}", "--output-format", "stream-json", "--verbose"]
```

Keep any other options you already pass. With tracing on, cm reads the stream as it
arrives and sends these spans under `cm.worker`, with the same labels. With
`--output-format json` it sends neither. The result, usage and cost are the same either way.

- `cm.tool_call` runs from the call to its result, with `gen_ai.tool.name` and
  `gen_ai.tool.call.id`. Its `cm.outcome` is `succeeded`, `tool_failed` (with error status)
  or `no_result`. A call with no result ends when the command does.
- `cm.model_reply` has `gen_ai.response.model` and the input, cache read and cache write
  tokens. Its end is Claude's timestamp on the reply's last part. Its start is an estimate:
  the end of what came before it, so retries and hooks in between count as the reply.
  Output tokens are left out because Claude prints only the count from when the reply
  began. The run's total is on `cm.worker`.

A subagent's spans carry the ID of the `Agent` call that started it in `cm.agent_call`. They
overlap the agent's own spans, so leave them out when adding up its time. The spans never
include prompts, tool input or tool output. The agent's log does hold them, because cm
passes on everything the harness prints.

When any `OTEL_*` variable or a `[telemetry]` endpoint is present, the runner turns off
prompt logging and OTLP log export even if tracing is disabled or misconfigured. With none
set, the harness arguments and environment stay unchanged. Packets go to the agent on
standard input. Use the final collector URL because cm's HTTP exporter follows no redirects.

## Adjudication

A reader uses six commands to adjudicate a yield. `cm yields` lists the cards waiting on
one, oldest first; `cm moves --card <yield>` the moves that would go through now and those
refused; `cm packet --card <yield>` the packet it decides on; `cm queue --lane <lane>` the
lane's claim order and what holds each card. These read with the `read` token. Without
`--generation`, `cm packet` builds the packet from the card's view, the view of the card it is
filed on and those of the cards their histories name, its gates among them (its text, standing
and history, every verdict's findings, every submission's revision), and its last plain line is
the SHA-256 of the text above it.

`cm decide --card <yield> <move> --why-file why.toml --packet-sha256 <hash>` takes
`escalate`, `drop` or `resume`. `cm escalate --card <yield> --why-file why.toml
--packet-sha256 <hash>` also escalates.

When `cm moves` lists `replace`, the session may first commit and push the new card file
and its why to main in the repository that holds the cards. This leaves its one write on
the yield available. Use `git commit --trailer 'Cm-Registration: explicit'` for the
first commit and every correction. This keeps the loop from registering the replacement
as an independent card while the session checks the evidence or retries a refused move.
Only `replace` takes `--file`, `--at` and `--on`, all required.
For example, with `$hash` from `cm packet --card 'a~bug~1'`:

```sh
cm decide --card 'a~bug~1' replace --file a-2.md --at HEAD --on build \
  --why-file why.toml --packet-sha256 "$hash"
```

cm reads the file at the commit, which origin/main must hold. Its filename without the
extension names the new card, which follows the card the yield is filed on unless its lane is
`disputes` or `mac`. Before checking the why, cm uses the read token to
[count failed builds on that line](#when-a-card-line-stops). It prints the owner's answer if the
count restarts from one. At two failed builds cm prints the line, sends no move and files no stop
card. Otherwise the move includes the file and lane as for `cm child --front` and replaces the
subject in one write.

A refused replace wrote nothing on the yield. If the new file was refused, correct it,
commit it with the same trailer, push it and run replace again with the new commit.
If the line is stopped or replace is not listed, use `cm escalate`.

For every move, the why is the TOML document `take_move` describes. Before the move is
sent, every commit and `[<owner>/<name>:]<path>:<line>[-<line>]@<commit>` its
evidence cites must resolve: a bare citation in the current folder's checkout, one naming a
repository in the top folder of the checkout given by `--checkout <owner>/<name>=<folder>` or
in the current checkout when its `origin` is that repository. A piece of another kind is
checked when its ref reads as one of these or as a full commit id. Then the packet is built
again, and must still hash to the `<hash>` read. Any problem is named, and nothing is sent. cm
adds `move` when the why has none, and appends a `[provenance]` table, which the why must not
have: cm's version, `model` and `effort` from `CM_MODEL` and `CM_EFFORT`, `session` from
`CLAUDE_CODE_SESSION_ID` or `CODEX_THREAD_ID`, `packet_sha256`, and under `resolved` the full
commit each citation resolved to. A move is sent with the `adjudicate` token, minted with `cm
--epoch demo token mint --key signing.pem --template adjudicator --for 1h` and bound to that epoch.

The loop starts readers for adjudication in each configured epoch:

```toml
[adjudicate]
skill = "/path/to/skills/cm-adjudicator/SKILL.md"

[adjudicate.epochs.example]
harness = "claude-print"
model = "claude-opus-5-6"
effort = "high"
```

A `claude-print` kit uses the same [provider-wide order](#runner) as other agents. As in a lane table, it names its model by full ID, and every kit's model needs a
`[prices]` row. Otherwise the loop says what is wrong and starts no reader for adjudication in that epoch,
while the lanes go on.

Each pass, for each yield `cm yields` lists that has no session running, the loop starts one
fresh session with the epoch's harness from `[harnesses]`, in its own folder under
`adjudicate/sessions` beside the settings file. The session gets its own `read` token and an `adjudicate` token for the epoch, both ending an
hour and ten minutes after the start, and `cm` and `CM_EPOCH` set for that epoch. Its prompt says
to make one successful `cm decide` or `cm escalate` and end, and carries the skill file as read and the
yield's packet. With `codex exec`, cm adds `--skip-git-repo-check`, since the folder is no Git
checkout, and no result file or schema: the session ends with its write. The harness is stopped
after an hour, and its tokens are removed when it ends. Each run's usage goes into `cm spend`
under the lane `adjudicate`, priced from `[prices]`, whether or not it wrote.
The runner takes no move of its own on the menu: what to escalate is the session's, by the
skill. Each start writes `<launch>.log` in `adjudicate/logs`, and `<launch>.yield.json`, naming
the yield and its epoch. The loop remembers these and usage refusals across restarts. A pass holds
`adjudicate.lock` there from reading them, before its lanes' starts, to writing them, so loops
sharing the folder take turns. A session that ends
with its yield still listed has stalled unless the vendor refused it before any token use.
The loop retries when the account can start again. After `[run] adjudicate_tries`
stalls (default 2), the loop escalates the yield itself, with a why naming the stalled starts,
sent with a five-minute in-memory grant for `yield:decide:epoch` alone. Starts count against
`[run] ceiling` per hour, counting every start recorded there, and a session's account is held
by both usage windows and the spend limit like a lane's.

## Sealed forecasts

`cm forecast list` shows receipts for live cards so the people working on them cannot
see the predictions. After a card ships, is cancelled or is replaced, the row includes
the forecast and how the card ended. The command uses the read token and starts no agent.

To sample new work cards, add this table to the loop settings. Leave it out to disable
sampling. The model needs a price and the harness needs a command as for adjudication.

```toml
[preceptor]
prompt = "forecast.md"
harness = "claude-print"
model = "claude-opus-5-6"
effort = "high"
lanes = ["example"]
per_day = 2
```

After its other starts, the loop can start one paid reader on the oldest eligible card
with no prior claim or forecast. Only one reader runs at a time. Each start counts
towards `per_day` over the last 24 hours and the hourly `[run] ceiling` for this duty.
A failure, refusal, timeout (one hour) or invalid answer spends the start. The loop
remembers starts across restarts and never starts another reader for the same card.

The reader gets the prompt file followed by the registered card file, in a detached
checkout of main with no remote. It gets no cm token or preflight verdict. The prompt
must tell the reader to write `.cm/result.json` (at most 32768 bytes) in one of these forms:

```json
{"kind":"forecast","forecast":"…","first_failure":"…","confidence":0.7,"falsifier":"…"}
{"kind":"abstain"}
```

Use nonempty prose, confidence from 0 to 1 and an observation that would disprove
the forecast. The worker saves a valid answer before sending the run. The loop retries
an unacknowledged seal from that saved copy, even after a restart. Keep the session
files private. Logs, traces and status carry accounting information only. The status
file shows the current reader under `preceptor.active` and the last reader and its
cost under `preceptor.last_completed` while the next session runs.

## Reviewing rewrites

`cm clobber scan --repo owner/project` finds landed work that a later commit rewrote. It
reads every shipped card of every epoch with a read token (using the command's epoch's
token), and walks the first-parent commits of the repository's default branch after each
card's merge. Blame gives each deleted or changed line back to the commit it came from.

A pair of a card and a later commit is recorded when the commit rewrote enough of the
card's lines, or says it reverts the card's commit. These don't count: blank and
bracket-only lines, lines the commit adds back anywhere (whitespace aside), lockfiles,
snapshots and the paths you ignore. The card's lines are counted the same way, so a line it
only moved or reformatted is not its own. A commit of the card's own line, such as a later
version or a fix written under its bug card, is never a pair.

```sh
cm clobber scan --repo owner/project --dry-run
```

`--dry-run` prints the pairs and records nothing. Without it, each epoch's pairs are sent in
one request with that epoch's run token, and pairs already held are not sent again. An
epoch that can't be written is named, and the others are still recorded. The last lines
count the cards read, the commits walked, and the cards skipped with why.

A card shipped by force has no merge commit in cm. Its last submission gives the pull
request, which `gh` resolves, or the commit. `gh` also finds the pull request of a
rewriting commit that no card made. The scan keeps a bare clone in
`$XDG_STATE_HOME/cm/clobber/` (default `~/.local/state/cm/clobber/`), made from the
address the runner clones the repository from.

These settings, in the runner's `settings.toml` or the file `--settings` names, are optional.
The values shown are the defaults, except for `ignore`, which has none.

```toml
[clobber]
window_days = 30 # how long after a card's merge a commit counts
min_share = 10   # percent of the card's lines
min_lines = 10

[clobber.ignore] # beside lockfiles and snapshots
"owner/project" = ["openapi/api.json", "vendor/", "*.gen.rs"]
```

An ignored path is a whole path, a folder ending in `/`, or `*` and an ending. `packet` and
`judge` read the same list, so give them the scan's `--settings`.

`cm clobber list --epoch demo` shows each candidate and its current verdict. Add
`--unjudged` for just the candidates awaiting a verdict, or `--json` to see the full
records. Both list and packet use the read token.

Set `CM_CARDS_DIR` to the cards folder in a local checkout, or pass `--cards <folder>`.
It contains `<epoch>/<card>.md`. Run in the candidate repository with a matching origin,
or give its checkout explicitly. Both checkouts must have the relevant Git history.

```sh
cm clobber packet --epoch demo --id 7 --checkout owner/project=/path/to/project
```

When the later card shipped in another epoch, the packet finds it there with the same read
token. The packet includes the card files at their registered commits, checked against their
hashes. It shows where the rewritten lines came from and where they were just before
the later change, the corresponding diff hunks, the later commit message and the PR
body (read with `gh` when a PR is recorded). Its last line gives the SHA-256 of all
preceding bytes. With `--json` the fields are `packet` and `hash`.

For a verdict, use the hash and candidate in a TOML file such as this one, replacing
the example references with the commits and lines you checked.

```toml
verdict = "clobber"
code = "superseded"
packet = "<64 hex digits>"
rule = "The replacement handles a different input format."
confidence = "medium"
falsifier = "A caller still uses the old format."

[candidate]
epoch = "demo"
id = 7

[[evidence]]
kind = "path"
ref = "owner/project:src/input.rs:2-8@abc1234"
says = "The parser for the old format was removed."

[[alternatives]]
verdict = "not-clobber"
kind = "refactor"
why_not = "The new parser rejects the old format."
```

Use `alternatives = []` before the first table if there were none. Set `CM_MODEL`
and `CM_SKILL_REVISION` or supply `--model` and `--skill-revision`. Mint the epoch's
label token with `cm token mint` using `--template judge`. Judge also needs the read
token to rebuild the packet. Give the same checkout options as for packet, plus
any other checkouts cited in the why.

```sh
cm clobber judge --epoch demo --id 7 --why why.toml --checkout owner/project=/path/to/project
cm clobber correct --epoch demo --id 7 --verdict not-clobber --kind rollback --reason "We reverted to restore service."
```

Judge resolves evidence as for `cm decide` before contacting the API. It sends the
original TOML once if the packet still matches. The API checks the full why and
accepts only one verdict. An admin correction appends the owner's reason verbatim.
For either command, `clobber` takes a code (`wrong-problem`, `wrong-shape`,
`over-built`, `taste`, `superseded`) and `not-clobber` takes a kind (`follow-on`,
`own-fix`, `refactor`, `mechanical`, `rollback`).

## cm-ci in a workflow

`cm-ci`, in [`cm-ci/`](cm-ci), holds checks a release workflow runs, such as `cm-ci
private-package`. cm's own release workflows run `cm-ci version-commit` from the checkout to make
the commit a `cm-X.Y.Z` tag goes on. Then `cm-ci release-ci` runs the same checks as `cm-ci check-tag`
and asks whether the release can reuse CI from `main`. It waits up to 15 minutes for a run in
progress. When it cannot confirm a passing run for the source, the workflow runs CI on the tag.
The workflow that puts Dependabot's Cargo patches in the merge queue asks `cm-ci dependabot-patch`, which
reads a commit message on standard input and answers `yes` or `no`, with the reasons for a `no` on
standard error.
Pushing a `cm-ci-X.Y.Z` tag on a commit on `main`, matching
`cm-ci/Cargo.toml`'s version, publishes static Linux builds for x86-64 and ARM64. Each comes with a
`.sha256` file and a provenance attestation. These releases are never marked latest, so
`releases/latest` keeps serving `cm`. A workflow on either kind of Linux runner fetches a pinned
version, checks it and puts it on `PATH` with:

```yaml
- name: Install cm-ci
  env:
    CM_CI_VERSION: 0.2.0
  run: |
    archive="cm-ci-$CM_CI_VERSION-$(uname -m)-unknown-linux-musl"
    base="https://github.com/dekopon-agents/cm/releases/download/cm-ci-$CM_CI_VERSION"
    curl -fsSLO "$base/$archive.tar.gz"
    curl -fsSLO "$base/$archive.tar.gz.sha256"
    sha256sum -c "$archive.tar.gz.sha256"
    tar -xzf "$archive.tar.gz"
    echo "$PWD/$archive" >> "$GITHUB_PATH"
- run: cm-ci --version
```

To check the provenance too, add `gh attestation verify "$archive.tar.gz" --repo
dekopon-agents/cm` after the checksum, with `GH_TOKEN: ${{ github.token }}` in `env`.

A release that publishes to crates.io runs this before it tags anything:

```sh
cm-ci crate-names .github/release-crates.txt
```

The file lists the crates, one name a line, with `#` comments. Trusted Publishing can't create a
crate, so a new name has to be on crates.io first. The command asks crates.io for each name and
exits 0 when all exist. It exits 1 when one is missing, and names it: its owner publishes it once
by hand, then adds its trusted publisher. It also exits 1, and says so, when crates.io gives no
answer after three tries, and exits 2 when the file can't be read or isn't a list of names. It
needs no login, and can't see a crate that exists but has no trusted publisher.
