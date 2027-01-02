# coordinator-mcp

A local program that lets one Claude chat lead other coding agents, with reviews it can't skip.

You describe a feature to a **lead** agent.
It drafts a plan, and you approve it.
**Coders** write the code, each in its own git worktree.
Every commit is then checked by **reviewers** from different providers: Claude, Codex and Antigravity, or the ones you choose.
Nobody sees a review until all are in, so no reviewer is swayed by another.
What they find goes back to the coder, and the next commit gets new reviews.
Nothing is merged until you approve it.

The rules are in the program, not in the prompts.
It refuses to merge when:

- a review is missing
- the code changed since the reviews, or has uncommitted changes
- a blocking finding is open, unless you accepted it yourself

Agents run in [Termic](https://github.com/simion/termic), where you can watch and type to each one.
Tasks and discussions are on a local [Vercel Board](https://github.com/vercel/board).

## What you need

- A Mac. The reviewers are kept apart by Termic's sandbox, which exists only on macOS. See [Other systems](#other-systems).
- Termic, open, with its `termic` command installed, and your repository added as a project that doesn't run in Docker by default
- Claude Code (2.1.323 or newer), Codex and Antigravity, installed and signed in. You can leave out a reviewer in [Settings](#settings)
- Rust 1.91 or newer, Node.js 22 or newer, and git 2.40 or newer

## Start

```sh
cargo install --git https://github.com/radumarias/coordinator-mcp
coord trust
coord serve
```

`coord trust` opens Claude Code in the folder that will hold all reviews. Choose to trust it, then leave with `/exit`.
Without that, Claude asks at every review, and the review waits for you.

Leave `coord serve` running. Ctrl-C stops it, after a merge that has begun. Press it twice not to wait for that.
The first start downloads Board. Then, in another terminal:

```sh
cd your-repository
coord lead
```

A new Termic tab opens with the lead. Tell it what you want built.
If you close that tab, the same command brings it back.
Finished work is merged into the branch that is checked out, or the one you name with `--target`.
Nothing is pushed.

| Command | What it does |
| --- | --- |
| `coord serve` | Runs the coordinator, and Board if it isn't running. It never opens Termic by itself |
| `coord lead [--repo PATH] [--target BRANCH] [--accept-git-settings]` | Opens a lead for a repository, or tells you where it is |
| `coord trust` | Trusts the folder of the reviews in Claude Code, once |
| `coord status` | Shows what runs and what waits for you |
| `coord approve N`, `coord reject N` | Answers a question outside the chat |

The program asks for your approval in the lead's chat, as a form that is for you and not for the lead.
If the chat can't show it, use `coord approve`.

### The panel

A Termic with panels also shows a **Coordinator** tab on the right, beside the lead's chat.
It lists what needs you, what is running and what is done.
You can answer a question there with a button, and click a coder to read its conversation and write to it.
A review shows only as "In, hidden" until all are in. Then you can read them there, under the task.

Panels aren't in a Termic release yet. They are on the `coordinator-panel` branch of [this fork](https://github.com/radumarias/termic/tree/coordinator-panel).
With any other Termic everything works the same, without the tab, except for one thing.
That Termic doesn't say when an agent asks something before it has begun, such as whether you trust a folder.
The coordinator then types nothing into that agent, and tells you. Answer in the agent's tab, and then cancel the plan and start it again.

To read the discussions yourself, open <http://127.0.0.1:4100> while `coord serve` runs.

## Settings

Everything is in `~/.coord`, or in `$COORD_HOME`. `config.toml` there is optional. These are the defaults:

```toml
listen = "127.0.0.1:4110"
reviewers = ["claude", "codex", "antigravity"]  # who reviews, at least one. For plans drafted from now on
only_available_agents = false    # true leaves out reviewers that aren't installed or are off in Termic
reviewer_isolation = "required"  # or "best-effort"

[board]
url = "http://127.0.0.1:4100/api/board"
start = true                     # start Board when nothing answers there

[termic]
# command = "/path/to/termic"    # otherwise $TERMIC_CLI, then termic on the path

[timing]
tick_ms = 2000                   # how often it looks for work to start
wait_secs = 600                  # how long one wait for an agent lasts
nudge_ms = 60000                 # how long an agent may be idle before a reminder
max_nudges = 3                   # reminders before the lead is told
```

## What it does and doesn't protect against

It protects against mistakes: a skipped review, a late change, a lead that is too eager.
It isn't a wall against a hostile agent on your own account.

- All agents run in Termic's sandbox, and because of that, without asking you for permission at each step.
- For the lead and the coders the sandbox covers files, not the network. They can write to their own worktree and to the repository's `.git`, not to the rest of your checkout, other worktrees or `~/.coord`. The lead works in your checkout itself.
- They can't reach your signing keys either, so coders' commits aren't signed. The coordinator makes the merge commit outside the sandbox, and signs it when your git settings say so. That isn't enough for a branch that accepts only signed commits.
- They need `.git` to commit, so one that set out to could move your branches, change the hooks and settings there that your own git commands run, or read another coder's token. Protect your main branch on GitHub if that matters.
- The coordinator itself runs git outside the sandbox. It refuses to when a git setting of the repository was added or changed since the lead was started, until you accept them: `coord lead` shows them. It doesn't notice a setting that was removed. A coder that changes them in the instant between that look and the git command gets past it, and so does one that changes a script in its worktree which your own settings already run.
- The lead can read its own token. One that set out to could answer the approval form with it, instead of you. The buttons in the panel and `coord approve` are out of its reach.
- For the reviewers it covers the network too.
- A sandboxed reviewer works in a small repository of its own, with the commit and the last 50 before the branch. It can't change your repository, and it can't read the other reviewers' folders or the rest of `~/.coord`. Files in Git LFS are only pointers there. A Claude reviewer may be able to read Claude Code's own history in `~/.claude`.
- Don't restart a reviewer by hand when its tab was closed or its program ended. Termic would work out its sandbox again, from a folder the reviewer could have changed. The coordinator starts another reviewer instead.
- Termic's sandbox leaves some of your own files writable to agents, such as `~/.gitconfig` and `~/.zshrc`. Programs named there run outside the sandbox, the next time you or the coordinator use git or you open a terminal.
- A project's archive script finds a reviewer's folder already gone, because Termic runs that script outside the sandbox.
- Merges run none of the repository's git hooks.
- While a tab asks you something, the coordinator types nothing into it. If a prompt opens in the instant between that look and the typing, the message can still answer it. For the coordinator's own questions, the first choice is therefore to reject.
- A message that Termic lost is typed again. In rare cases an agent gets one twice, for example when you restart the coordinator while the message waits in Termic.
- What the coordinator knows is in `~/.coord/state.json`. Board shows it. Changing a task on Board by hand changes nothing else.

## Other systems

On Linux there is no sandbox to keep reviewers apart.
Set `reviewer_isolation = "best-effort"` to go on without one: reviewers are then only asked not to look.

## Not in this version

Brainstorming with several models, notes that carry over between features, a history of why code was written, teams, and Antigravity as a coder.

## Development

```sh
npm ci --prefix tests/board   # the real Board, for the tests
cargo test
```

The tests use a real Board and real git repositories. `tests/support/fake-termic.mjs` stands in for Termic, and the tests play the agents.

Another way to run agents needs one new implementation of `AgentRunner` in `src/runner`.
