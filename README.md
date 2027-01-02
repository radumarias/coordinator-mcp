# coordinator-mcp

A local program that lets one Claude chat lead other coding agents: coders, reviewers that don't see each other's work, and merges that you approve.

You describe a feature to a **lead** agent.
It answers questions itself, and hands every change over: to the task it belongs to, or in a new plan, which it starts right away.
**Coders** write the code, each in its own git worktree.
The lead decides how a finished commit is checked, the way your own instructions (`~/.claude/CLAUDE.md`) and the repository's say.
It can look itself, or call **reviewers** from different providers: Claude, Codex and Antigravity, or the ones you choose.
Nobody sees a review until all are in, so no reviewer is swayed by another.
What they find goes back to the coder, as often as it takes.
Then you are asked whether to merge.

After a merge the worktree and the tab are put away, and the coder's conversation stays.
When something comes up later, the lead searches the past tasks, and gives it to the coder who did that work.

These rules are in the program, not in the prompts:

- A plan starts without a question, unless you set `ask_before_start = true`. One that merges without asking you always waits for your yes.
- Every merge waits for your yes, and the question says how the commit was reviewed and which blocking findings are open. To go without it, see [Merging without a question](#merging-without-a-question).
- Nothing is merged while reviews are under way, when the code changed since the coder reported it, or with uncommitted changes.
- A review stays sealed until all are in.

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
It answers questions, and gives all work to coders, also setup and research. It can't edit files, and its terminal takes only commands that look at things, such as `git log`, and `git push`. To run another command in its chat yourself, type it after a `!`.
If you close that tab, the same command brings it back.
Finished work is merged into the branch that is checked out, or the one you name with `--target`.
Coders commit as you would, signed if you sign yours, and push their own branch when the work needs it. They don't ask first, unless your instructions say so. An agent in the sandbox signs with a copy of your public key from when it was started. After you renew that key, archive the lead in Termic and start it again.
The coordinator itself pushes nothing.

| Command | What it does |
| --- | --- |
| `coord serve` | Runs the coordinator, and Board if it isn't running. It never opens Termic by itself |
| `coord lead [--repo PATH] [--target BRANCH] [--accept-git-settings] [--wait]` | Opens a lead for a repository, or shows the one that is there. `--wait` waits for a coordinator that is still starting |
| `coord trust` | Trusts the folder of the reviews in Claude Code, once |
| `coord status` | Shows what runs and what waits for you |
| `coord approve N`, `coord reject N` | Answers a question outside the chat |

The program asks for your approval in the lead's chat, as a form that is for you and not for the lead.
If the chat can't show it, use `coord approve`.

### From Termic, without a terminal

Termic can run all of this for you. In **Settings > Companions**, add one:

| Field | What to enter |
| --- | --- |
| Name | `Coordinator` |
| Command | `coord serve` |
| Open for a project | `coord lead --wait` |
| Start with Termic | on |

Termic then starts the coordinator and Board, starts them again if they fail, and stops the coordinator when you quit.
To start a lead, open the **+** menu of a project and choose **Coordinator**. If the lead is there already, this takes you to its tab.
When git settings of the repository changed, Termic shows them and asks you first.
Stop a `coord serve` that runs in a terminal before you add it there, because only one can run.
`coord trust` still needs a terminal, once.

This needs the same fork of Termic as the panel.

### The panel

A Termic with panels also shows a **Coordinator** tab on the right, beside the lead's chat.
It lists what needs you, what is running and what is done.
You can answer a question there with a button, and click a coder to read its conversation and write to it.
Under what is done, the conversation is still there to read.
A review shows only as "In, hidden" until all are in. Then you can read them there, under the task.

Panels aren't in a Termic release yet. They are on the `coordinator-panel` branch of [this fork](https://github.com/radumarias/termic/tree/coordinator-panel).
With any other Termic everything works the same, without the tab, except for one thing.
That Termic doesn't say when an agent asks something before it has begun, such as whether you trust a folder.
The coordinator then types nothing into that agent, and tells you. Answer in the agent's tab, and then cancel the plan and start it again.

To read the discussions yourself, open <http://127.0.0.1:4100> while `coord serve` runs.

### Merging without a question

Ask the lead for it in a plan, for example "merge it without asking me when the tests pass".
The question that starts the plan then says so, and your yes to that covers its merges.
To have it for all plans, set `auto_merge = true` in the settings.
You are still asked when a blocking finding is open.
A task that is opened again after its merge asks too, unless the setting is on.

### Sandbox and permissions

The lead and the coders start as you have set new tasks up in Termic, for all projects or for this one:

| Termic's setting | The lead and the coders |
| --- | --- |
| Off, or Monitor | The same. They use their own Auto mode, in which the agent's program checks risky steps itself and asks you about some |
| Any other | Termic's sandbox for files, and in there they never ask for permission. They need the network to reach the coordinator |

If you turned YOLO on in Termic, they skip all permission questions without a sandbox too.
Nobody asks you before an agent calls one of the coordinator's own tools. The coordinator still asks you itself before a plan starts and before a merge.
A Claude agent follows your own Claude Code settings, so Auto mode is what you get unless you chose another mode there.
Reviewers run in the full sandbox, whatever Termic is set to, because that is what keeps them apart.

This needs the same fork of Termic as the panel. Any other Termic starts them in the sandbox for files.
So does bringing a coder back after the merge: elsewhere a new coder gets the task, with what the first one was told.

### Signing and pushing

In the sandbox, commits are signed with your GPG key when your git settings say so.
The private key stays with the GPG agent outside. In the sandbox there is only a copy of your public key, in a folder for that one agent.
Pushing over SSH uses your SSH agent. When it has no key, the coordinator loads the ones whose passphrase is in the macOS keychain.
Signing with an SSH key isn't supported in the sandbox.

## Settings

Everything is in `~/.coord`, or in `$COORD_HOME`. `config.toml` there is optional. These are the defaults:

```toml
listen = "127.0.0.1:4110"
reviewers = ["claude", "codex", "antigravity"]  # who can be asked to review, at least one
only_available_agents = false    # true leaves out reviewers that aren't installed or are off in Termic
reviewer_isolation = "required"  # or "best-effort"
ask_before_start = false         # true asks you before a plan starts
auto_merge = false               # true merges without asking you, unless a blocking finding is open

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

It protects against mistakes: a late change, a reviewer that follows another, a lead that is too eager. What the lead's terminal refuses is one of these: a lead that set out to could get around it.
It isn't a wall against a hostile agent on your own account.

- Without a sandbox, an agent can do whatever you can on this machine. That includes reading sealed reviews and the coordinator's own token in `~/.coord`, and with that token it could answer your questions itself. The rest of this list is about agents in the sandbox.
- An agent in the sandbox works without asking you for permission at each step.
- A plan starts without asking you, so text that misleads the lead, from a web page or an issue for example, can set a coder to work. `ask_before_start = true` puts your yes before that.
- For the lead and the coders the sandbox covers files, not the network. They can write to their own worktree and to the repository's `.git`, not to the rest of your checkout, other worktrees or `~/.coord`. The lead works in your checkout itself.
- They can use your keys while the key agents have them unlocked: sign anything as you, and push wherever your SSH key or git credentials can. Their own GPG setup can't export or delete your keys, but the sandbox doesn't keep them from your main GPG agent, which lets a program that asks it directly do both. A passphrase protects a key from being exported that way. Protect the branches that matter on the server.
- They need `.git` to commit, so one that set out to could move your branches, change the hooks and settings there that your own git commands run, or read another coder's token. Protect your main branch on GitHub if that matters.
- The coordinator itself runs git outside the sandbox. It refuses to when a git setting of the repository was added or changed since the lead was started, until you accept them: `coord lead` shows them, and so does Termic when it opens the lead. It doesn't notice a setting that was removed. A coder that changes them in the instant between that look and the git command gets past it, and so does one that changes a script in its worktree which your own settings already run.
- The lead can read its own token. One that set out to could answer the approval form with it, instead of you. The buttons in the panel and `coord approve` are out of its reach.
- For the reviewers it covers the network too.
- A sandboxed reviewer works in a small repository of its own, with the commit and the last 50 before the branch. It can't change your repository, and it can't read the other reviewers' folders or the rest of `~/.coord`. Files in Git LFS are only pointers there. A Claude reviewer may be able to read Claude Code's own history in `~/.claude`.
- Don't restart a reviewer by hand when its tab was closed or its program ended. Termic would work out its sandbox again, from a folder the reviewer could have changed. The coordinator starts another reviewer instead.
- Termic's sandbox leaves some of your own files writable to agents, such as `~/.gitconfig` and `~/.zshrc`. Programs named there run outside the sandbox, the next time you or the coordinator use git or you open a terminal. The same goes for programs in `~/.cargo/bin` and `~/.local/bin`, `coord` itself among them: when Termic runs it as a companion, it starts again without a click from you.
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
