// Read-only shell gate of the Pi plan extension. Run: node --test tests/js
import assert from "node:assert/strict";
import { test } from "node:test";
import extension, { isReadOnlyCommand, planBlockReason } from "../../src/provider/pi/plan_extension.js";

test("runs commands that only read", () => {
  for (const command of [
    "ls -la src", "cat a.txt | head -20", "rg -n 'foo|bar' src && wc -l src/main.rs",
    "git log --oneline -5", "git -C ../other --no-pager diff HEAD~1 -- src", "git branch -a",
    "git stash list", "git status; git show HEAD", "grep -rn \"end$\" src", "find . -name '*.rs' -type f",
    "sed -n '10,20p' file", "sort -u a | uniq -c", "ls *.ts", "cat missing 2>/dev/null", "ls 2>&1 | head",
    "cd src && ls", "echo 'a > b; rm -rf $HOME'", "date +%F", "ls\npwd", "[ -f a ] && cat a",
  ]) assert.equal(isReadOnlyCommand(command), true, command);
});

test("blocks everything that may write, run programs or hide a command", () => {
  for (const command of [
    "", "   ", "rm -rf x", "cat a; rm b", "cat a && touch b", "ls | xargs rm", "ls & rm x", "ls || python x.py",
    "echo x > f", "echo x >> f", "echo x 2> f", "echo x &> f", "cat <<EOF\nEOF", "echo a >/dev/nullx", "echo x 3>/dev/null",
    "echo $(rm x)", "echo `rm x`", "echo \"$(rm x)\"", "$CMD", "ls ${x}", "(rm x)", "{ rm x; }", "ls \\\n; rm x",
    "ls\nrm x", "FOO=1 ls", "env rm x", "sudo ls", "bash -c ls", "\\rm x", "r\\m x", "'rm' x", "ls |& tee f",
    "find . -delete", "find . -exec rm {} +", "find . -fprint f", "find *", "sort -o out in", "sort -uo out in",
    "sort --outp=out in", "sort --comp=sh in", "sort *", "uniq in out", "tree -o f", "tree -R", "date -s 1", "date 0101", "file -C", "file --comp",
    "rg --pre sh x", "rg --pre=sh x", "sed -i s/a/b/ f", "sed -n 'w f' g", "sed -n 1p f -i", "sed -n '1e rm' f", "awk 1",
    "git push", "git commit -m x", "git checkout .", "git -c core.pager=sh log", "git log --output=f", "git diff --outp=f",
    "git diff --ext-diff", "git grep -Osh x", "git grep --open-files-in-pager=sh x", "git branch new", "git branch -D x",
    "git tag v1", "git stash", "git remote add a b", "git worktree add x", "cargo test", "curl x", "tee f", "cat 'unclosed", "ls #x",
  ]) assert.equal(isReadOnlyCommand(command), false, command);
});

test("gates tools by name and read-only hint", () => {
  assert.equal(planBlockReason("read", {}), undefined);
  assert.equal(planBlockReason("mcp__todex_ssh__ssh_exec", {}), undefined);
  assert.equal(planBlockReason("mcp__docs__search", {}, { readOnlyHint: true }), undefined);
  for (const name of ["edit", "write", "Agent", "workflow", "TaskExecute", "mcp__docs__search", "mcp", "anything"]) {
    assert.ok(planBlockReason(name, {}), name);
  }
  assert.ok(planBlockReason("Agent", {}, { readOnlyHint: true }));
});

/** A minimal Pi extension host. */
function host() {
  const state = { active: ["read", "bash", "edit", "write"], handlers: {}, commands: {}, tools: {} };
  extension({
    getActiveTools: () => [...state.active],
    getAllTools: () => Object.values(state.tools),
    setActiveTools: (names) => { state.active = names; },
    registerCommand: (name, options) => { state.commands[name] = options.handler; },
    registerTool: (tool) => { state.tools[tool.name] = tool; },
    on: (name, handler) => { state.handlers[name] = handler; },
  });
  state.submit = (answer) => state.tools.ExitPlanMode.execute("id", { plan: "1. Do it" }, undefined, undefined, {
    ui: { editor: async (title, plan) => { state.review = [title, plan]; return answer && JSON.stringify(answer); } },
  });
  const entries = [];
  state.prompt = async () => {
    const result = await state.handlers.before_agent_start({ messageType: "user" }, { sessionManager: { getBranch: () => entries } });
    if (result) entries.push({ type: "custom_message", ...result.message });
    return result;
  };
  return state;
}

test("a session resumed after its process stopped while planning is not in plan mode", async () => {
  const pi = host();
  pi.active.push("ExitPlanMode");
  await pi.handlers.session_start({ reason: "resume" });
  assert.deepEqual(pi.active, ["read", "bash", "edit", "write"]);
  assert.equal(await pi.prompt(), undefined);
});

test("an approval ends plan mode", async () => {
  const pi = host();
  assert.equal(await pi.handlers.tool_call({ toolName: "write", input: {} }), undefined);
  await pi.commands["todex-plan"]("on");
  await pi.commands["todex-plan"]("on");
  assert.deepEqual(pi.active, ["read", "bash", "edit", "write", "ExitPlanMode"]);
  assert.equal((await pi.handlers.tool_call({ toolName: "write", input: {} })).block, true);
  const { message } = await pi.prompt();
  assert.equal(message.display, false);
  assert.match(message.content, /plan mode is on/);

  await assert.rejects(pi.submit({ decision: "reject", message: "Add tests" }), /Add tests/);
  await assert.rejects(pi.submit(undefined), /did not approve/);
  assert.equal((await pi.submit({ decision: "approve_later" })).terminate, true);
  assert.equal((await pi.handlers.tool_call({ toolName: "write", input: {} })).block, true);

  assert.match((await pi.submit({ decision: "approve" })).content[0].text, /Implement/);
  assert.deepEqual(pi.review, ["todex:plan-review", "1. Do it"]);
  assert.deepEqual(pi.active, ["read", "bash", "edit", "write"]);
  assert.equal(await pi.handlers.tool_call({ toolName: "write", input: {} }), undefined);
  assert.match((await pi.prompt()).message.content, /plan mode is off/);
  assert.equal(await pi.prompt(), undefined);
  await assert.rejects(pi.submit({ decision: "approve" }), /Plan mode is off/);
});
