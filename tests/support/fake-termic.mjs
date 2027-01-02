#!/usr/bin/env node
// Stands in for the `termic` command line in tests. It keeps tasks as files under
// FAKE_TERMIC_DIR and makes real git worktrees, but starts no agent: the test plays the agents
// by writing files and setting each task's state.
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, readdirSync, realpathSync, renameSync, rmSync, writeFileSync, appendFileSync } from "node:fs";
import { join } from "node:path";
import { createInterface } from "node:readline";

const root = process.env.FAKE_TERMIC_DIR;
mkdirSync(root, { recursive: true });
if (existsSync(join(root, "app-not-running"))) fail(4, "termic is not running");

function fail(code, message) {
  process.stderr.write(`termic: ${message}\n`);
  process.exit(code);
}
const git = (cwd, ...args) => execFileSync("git", args, { cwd, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] }).trim();
const tasks = () => readdirSync(root).filter((f) => f.endsWith(".task.json")).map((f) => JSON.parse(readFileSync(join(root, f), "utf8")));
const save = (task) => {
  const file = join(root, `${task.id}.task.json`);
  writeFileSync(`${file}.new`, JSON.stringify(task, null, 2));
  renameSync(`${file}.new`, file);
};
const tabState = (now) => (now === "unknown" ? undefined : now === "needs_input" ? "waiting" : now);
const isOff = (name) => ["inactive", "exited"].includes(name);
const state = (id, value) => writeFileSync(join(root, `${id}.state`), value);
const find = (sel) => tasks().find((t) => !t.archived && (t.id === sel || t.name === sel)) ?? fail(1, `no task "${sel}"`);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const workState = (t) => readFileSync(join(root, `${t.id}.state`), "utf8").trim();
const summary = (t) => ({ id: t.id, name: t.name, project: "p", agent: t.agent, branch: t.branch, base_branch: "main", path: t.path, is_main_checkout: t.main, created: "" });

const [verb, ...rest] = process.argv.slice(2);
const flags = {}, words = [], agentArgs = [];
if (!rest.includes("--no-launch")) fail(9, "this would open Termic again after the person quit it");
const boolean = new Set(["--no-launch", "--worktree", "--main", "--yolo", "--json", "--no-group", "--queue", "--yes", "--resume", "--wait", "--help", "--no-setup"]);
for (let i = 0; i < rest.length; i++) {
  const a = rest[i];
  if (a.startsWith("--arg=")) agentArgs.push(a.slice(6));
  else if (boolean.has(a)) flags[a] = true;
  else if (a.startsWith("-")) flags[a] = rest[++i];
  else words.push(a);
}
const text = flags["-p"] === "-" ? readFileSync(0, "utf8") : flags["-p"];

if (verb === "new" && flags["--help"]) {
  console.log("Create a task. --allow-path PATH");
} else if (verb === "new") {
  const name = words[0];
  // Termic goes on with this even when nobody waits for the answer any more.
  while (existsSync(join(root, "slow-start"))) await sleep(25);
  if (tasks().some((t) => !t.archived && t.name === name)) fail(1, `a task named "${name}" already exists in this project`);
  const id = `t${tasks().length + 1}-${process.pid}`;
  let path = process.cwd(), branch = "main";
  if (flags["--from"]) {
    if (flags["--project"] !== "p1") fail(1, `no project named "${flags["--project"]}"`);
    path = flags["--from"];
    branch = "HEAD";
    const listed = git(readFileSync(join(root, "project"), "utf8"), "worktree", "list", "--porcelain").split("\n");
    if (!listed.includes(`worktree ${realpathSync(path)}`)) fail(1, "that path is not a worktree of this repo");
  } else {
    writeFileSync(join(root, "project"), process.cwd());
  }
  if (flags["--worktree"]) {
    branch = `termic/${name}`;
    path = join(root, "worktrees", name);
    // A branch from an earlier agent of that name stays.
    while (git(process.cwd(), "branch", "--list", branch)) branch += "-2";
    git(process.cwd(), "branch", "--no-track", branch, flags["--base"]);
    git(process.cwd(), "worktree", "add", "-q", path, branch);
  }
  const task = { id, name, agent: flags["--agent"], path, branch, main: !!flags["--main"], repo: process.cwd(), sandbox: flags["--sandbox"] ?? "off", yolo: !!flags["--yolo"], args: agentArgs, prompt: text };
  const parent = !flags["--no-group"] && tasks().find((t) => t.id === process.env.TERMIC_TASK_ID);
  if (parent) task.group = parent.id;
  // A window that reloads loses a prompt that is still being typed. The state comes before the task
  // is there to see, so that a test that then stops the agent has the last word.
  const starts = [["asks-at-start", "needs_input"], ["programs-are-missing", "exited"], ["prompts-get-lost", "done"]];
  state(id, starts.find(([file]) => existsSync(join(root, file)))?.[1] ?? "working");
  save(task);
  console.log(JSON.stringify({ task: summary(task) }));
} else if (verb === "send" && flags["--help"]) {
  const old = ["no-panel", "types-into-menus"].some((file) => existsSync(join(root, file)));
  console.log(old ? "Prompt a task's agent." : "Prompt a task's agent. A menu on the agent's screen is not typed into.");
} else if (verb === "send") {
  const t = find(words[0]);
  if (isOff(workState(t)) && !flags["--resume"]) fail(1, "no agent is running");
  if (flags["--wait"] && workState(t) === "unknown") fail(1, "work-done detection is off for this agent");
  const events = flags["--output-format"] === "stream-json";
  const say = (event) => events && console.log(JSON.stringify({ event }));
  if (flags["--queue"] && existsSync(join(root, "queues")) && workState(t) === "working") {
    say("queued");
    while (workState(t) === "working") {
      // A window that reloads forgets its queue.
      if (existsSync(join(root, "reloads"))) process.exit(9);
      await sleep(25);
    }
    if (isOff(workState(t))) fail(1, "the agent went away while waiting");
  }
  // Before the message is there to see, so that a test that then stops the agent has the last word.
  state(t.id, "working");
  appendFileSync(join(root, `${t.id}.inbox`), JSON.stringify(text) + "\n");
  say("prompt_delivered");
  while (flags["--wait"] && workState(t) === "working") await sleep(25);
  console.log(JSON.stringify({ task_id: t.id }));
} else if (verb === "wait") {
  const t = find(words[0]);
  if (workState(t) === "inactive") fail(1, "no agent is open in this task");
  const until = Date.now() + parseInt(flags["--timeout"]) * 1000;
  for (;;) {
    if (JSON.parse(readFileSync(join(root, `${t.id}.task.json`), "utf8")).archived) fail(1, "the task is gone");
    const now = readFileSync(join(root, `${t.id}.state`), "utf8").trim();
    const code = { done: 0, exited: 0, needs_input: 3, unknown: 1 }[now];
    if (code === 1) fail(1, "work-done detection is off for this agent");
    if (code !== undefined) { console.log(JSON.stringify({ task_id: t.id, outcome: now })); process.exit(code); }
    if (Date.now() > until) { console.log(JSON.stringify({ task_id: t.id, outcome: "timeout" })); process.exit(7); }
    await sleep(25);
  }
} else if (verb === "project" && words[0] === "defaults") {
  // The default of a Termic that nobody changed.
  const said = existsSync(join(root, "defaults")) ? readFileSync(join(root, "defaults"), "utf8") : '{"sandbox": "off", "yolo": false}';
  if (said === "none") fail(2, "unrecognized subcommand 'defaults'");
  if (words[1] !== "p1") fail(1, `no project named "${words[1]}"`);
  console.log(said);
} else if (verb === "project") {
  const file = join(root, "project");
  if (words[0] === "add") writeFileSync(file, words[1]);
  const project = existsSync(file) && { id: "p1", name: "p", root_path: readFileSync(file, "utf8") };
  console.log(JSON.stringify(words[0] === "add" ? { project } : { projects: project ? [project] : [] }));
} else if (verb === "agents") {
  const missing = existsSync(join(root, "missing-agents")) ? readFileSync(join(root, "missing-agents"), "utf8").split(" ") : [];
  const agents = ["claude", "codex", "agy"].map((id) => ({ id, kind: "agent", enabled: !missing.includes(id), installed: true, usable: !missing.includes(id) }));
  console.log(JSON.stringify({ agents }));
} else if (verb === "status") {
  const t = find(words[0]);
  const docker = existsSync(join(root, "docker-by-default")) && t.branch === "HEAD";
  const now = workState(t);
  // A program that ended leaves its tab open.
  const tabs = now === "inactive" ? [] : [{ id: "tab1", index: 1, kind: "agent", live: now !== "exited", state: tabState(now) }];
  console.log(JSON.stringify({ task: { ...summary(t), work_state: now, sandbox: docker ? "off" : t.sandbox, tabs } }));
} else if (verb === "stop") {
  const t = find(words[0]);
  state(t.id, "inactive");
  console.log(JSON.stringify({ task_id: t.id, name: t.name, project: "p", stopped_agents: 1 }));
} else if (verb === "open") {
  appendFileSync(join(root, "opened"), `${find(words[0]).id}\n`);
  console.log("{}");
} else if (verb === "list") {
  const live = tasks().filter((t) => !t.archived);
  console.log(JSON.stringify({ tasks: live.map((t) => ({ ...summary(t), work_state: workState(t) })) }));
} else if (verb === "archive") {
  if (!flags["--yes"]) fail(1, "needs --yes");
  const t = find(words[0]);
  const script = join(root, "archive-script");
  // As in Termic: outside the sandbox, in the task's folder, and it may fail.
  if (existsSync(script)) try { execFileSync("sh", ["-c", readFileSync(script, "utf8")], { cwd: t.path }); } catch {}
  if (!t.main) {
    rmSync(t.path, { recursive: true, force: true });
    git(t.repo, "worktree", "prune");
  }
  save({ ...t, archived: true });
  console.log(JSON.stringify({ task_id: t.id, name: t.name, project: "p", killed_agents: 1 }));
} else if (verb === "restore") {
  if (existsSync(join(root, "no-restore"))) fail(2, "unrecognized subcommand 'restore'");
  const t = tasks().find((t) => t.archived && t.id === words[0]) ?? fail(1, `no archived task "${words[0]}"`);
  git(t.repo, "worktree", "add", "-q", t.path, t.branch);
  if (!flags["--no-setup"]) writeFileSync(join(t.path, "setup-ran"), "");
  state(t.id, "inactive");
  save({ ...t, archived: false });
  console.log(JSON.stringify({ task_id: t.id, name: t.name, project: "p", path: t.path }));
} else if (verb === "panel") {
  if (!flags["--help"]) appendFileSync(join(root, "panel-tries"), "x");
  // As an older Termic answers.
  if (existsSync(join(root, "no-panel"))) fail(2, "unrecognized subcommand 'panel'");
  if (flags["--help"]) process.exit(0);
  const t = find(words[0]);
  const file = (ext) => join(root, `${t.id}.${ext}`);
  const say = (event) => console.log(JSON.stringify(event));
  say({ event: "ready", owner_task: t.id });
  createInterface({ input: process.stdin })
    .on("line", (list) => {
      writeFileSync(file("panel.new"), list);
      renameSync(file("panel.new"), file("panel"));
    })
    .on("close", () => process.exit(0));
  setInterval(() => {
    if (existsSync(join(root, "app-not-running"))) fail(8, "connection to Termic lost");
    if (!existsSync(file("press"))) return;
    const press = readFileSync(file("press"), "utf8");
    rmSync(file("press"));
    say({ event: "press", ...JSON.parse(press) });
  }, 25);
} else fail(2, `unknown command ${verb}`);
