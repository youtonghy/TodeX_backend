// Managed by TodeX (`crate::provider::pi::plan_mode`). Loaded into every Pi
// runtime via `-e`. Pi has no Plan mode of its own: this extension keeps the
// agent read-only while TodeX plans, and hands the finished plan to TodeX for
// approval. It does nothing until TodeX turns planning on with
// `/todex-plan on`, and it is a tool gate, not an OS sandbox.

const COMMAND = "todex-plan";
const SUBMIT_TOOL = "ExitPlanMode";
/** Title of the dialog that carries a plan to TodeX (see `plan_mode.rs`). */
const REVIEW_TITLE = "todex:plan-review";

/** Marks this extension's messages; `details.planning` tells on from off. */
const MESSAGE_TYPE = "todex-plan-mode";

/** Tools that only read, or only touch the session's own task list. */
const READ_ONLY_TOOLS = new Set([
  SUBMIT_TOOL,
  "read",
  "grep",
  "find",
  "ls",
  // Its nested tool calls pass this gate one by one.
  "codemode",
  "tool_search",
  // pi-web-access
  "web_search",
  "fetch_content",
  "get_search_content",
  "source_check",
  // @tintinweb/pi-tasks; TaskExecute starts subagents and stays blocked.
  "TaskCreate",
  "TaskUpdate",
  "TaskList",
  "TaskGet",
]);

/** TodeX's own MCP tools: the daemon refuses their side effects in Plan mode. */
const TODEX_TOOL = /^mcp__todex_(ssh|desktop|agents)__/;

/** Subagents run in sessions of their own, which this extension is not part of. */
const SUBAGENT_TOOLS = new Set(["Agent", "subagent", "workflow", "TaskExecute"]);

const PLAN_INSTRUCTIONS = `[TodeX plan mode is on]
You are planning, not implementing. Investigate with read-only tools, then propose a plan.

- Do not change files, run commands with side effects, or start subagents: those calls are blocked until the user approves a plan.
- Shell commands are limited to read-only ones without redirection or command substitution (for example cat, ls, rg, git log, git diff).
- When the plan is complete, call the ${SUBMIT_TOOL} tool with the whole plan as Markdown in \`plan\`. That call is the only way to ask for approval; do not ask for it in text.
- If the user asks for changes, revise the plan and call ${SUBMIT_TOOL} again.
- After an approval, plan mode is off and you implement the plan.`;

const PLAN_ENDED = "[TodeX plan mode is off] The plan mode instructions above no longer apply: all tools are available again.";

/** Commands that only read, whatever their arguments. */
const SAFE_COMMANDS = new Set([
  "basename", "cat", "cd", "cksum", "cmp", "column", "comm", "cut", "df", "diff",
  "dirname", "du", "echo", "egrep", "false", "fgrep", "fold", "grep", "head", "id",
  "jq", "ls", "md5sum", "nl", "paste", "printf", "ps", "pwd", "readlink", "realpath", "rev",
  "sha256sum", "shasum", "stat", "strings", "tac", "tail", "test", "tr", "true", "type",
  "uname", "uptime", "wc", "whereis", "which", "whoami", "[",
]);

/** `find` actions that run commands or write files. */
const FIND_ACTIONS = /^-(exec|execdir|ok|okdir|delete|fprint|fprint0|fprintf|fls)$/;

/** Git subcommands that only read, as long as no option below writes. */
const GIT_READ = new Set([
  "blame", "cat-file", "describe", "diff", "diff-tree", "for-each-ref", "grep", "log",
  "ls-files", "ls-tree", "merge-base", "name-rev", "rev-list", "rev-parse", "shortlog",
  "show", "show-ref", "status",
]);

/**
 * Splits a shell command into the words of each simple command, or returns
 * null when it holds anything this gate does not follow: redirection (other
 * than discarding stderr or joining it to stdout), substitution, variables,
 * subshells, groups, background jobs, comments. `words.leadingGlob` marks a
 * word that starts with an unquoted glob, which may expand into an option.
 */
export function splitCommand(command) {
  const commands = [];
  let words = [];
  let word = null;
  let quote = null;
  const endWord = () => {
    if (word !== null) words.push(word);
    word = null;
  };
  const endCommand = () => {
    endWord();
    if (words.length === 0) return false;
    commands.push(words);
    words = [];
    return true;
  };
  for (let index = 0; index < command.length; index += 1) {
    const char = command[index];
    if (quote === "'") {
      if (char === "'") quote = null;
      else word += char;
      continue;
    }
    if (char === "`" || char === "$") {
      // `$` at the end of a double-quoted pattern (`"foo$"`) is a literal.
      const literal = char === "$" && quote === '"' && /["|) ]/.test(command[index + 1] ?? "");
      if (!literal) return null;
      word += char;
      continue;
    }
    if (char === "\\") {
      const next = command[index + 1];
      if (next === undefined) return null;
      index += 1;
      if (next === "\n") continue;
      // Within double quotes a backslash only escapes these.
      word = (word ?? "") + (quote === '"' && !/["\\$`]/.test(next) ? `\\${next}` : next);
      continue;
    }
    if (quote === '"') {
      if (char === '"') quote = null;
      else word += char;
      continue;
    }
    if (char === "'" || char === '"') {
      quote = char;
      word ??= "";
      continue;
    }
    if (char === ">" && (word === null || word === "1" || word === "2")) {
      const harmless = /^>(\s*\/dev\/null|&[12])(?=[\s;|&]|$)/.exec(command.slice(index));
      if (harmless) {
        word = null;
        index += harmless[0].length - 1;
        continue;
      }
    }
    if (char === ">" || char === "<" || char === "(" || char === ")") return null;
    // Braces and globs may expand into words this gate has not seen.
    if (char === "{" || char === "}") return null;
    if (char === "#" && word === null) return null;
    if (char === "\n" || char === ";") {
      if (!endCommand() && char === ";") return null;
      continue;
    }
    if (char === "&" || char === "|") {
      const doubled = command[index + 1] === char;
      if (char === "&" && !doubled) return null;
      if (doubled) index += 1;
      if (!endCommand()) return null;
      // `|&` also redirects stderr.
      if (command[index + 1] === "&") return null;
      continue;
    }
    if (char === " " || char === "\t") {
      endWord();
      continue;
    }
    if (word === null && words.length > 0 && /[*?[]/.test(char)) words.leadingGlob = true;
    word = (word ?? "") + char;
  }
  if (quote !== null) return null;
  endCommand();
  return commands;
}

/** Whether a short option cluster (`-rno`) may hold one of `letters`. */
function hasShort(args, letters) {
  return args.some((arg) => /^-[^-]/.test(arg) && [...letters].some((letter) => arg.includes(letter)));
}

function safeGit(args) {
  let index = 0;
  // Only these global options; `-c` and `--exec-path` can run programs.
  while (args[index]?.startsWith("-")) {
    if (args[index] === "-C") index += 2;
    else if (args[index] === "--no-pager") index += 1;
    else return false;
  }
  const subcommand = args[index];
  const rest = args.slice(index + 1);
  // `--output`, `--open-files-in-pager`, `--ext-diff` and `--textconv` write
  // files or run programs. Git accepts any unambiguous prefix of an option.
  if (rest.some((arg) => /^--(ou|op|ext|textc)/.test(arg))) return false;
  if (subcommand === "grep" && hasShort(rest, "O")) return false;
  if (GIT_READ.has(subcommand)) return true;
  if (subcommand === "branch") {
    return rest.every((arg) => /^(-a|-r|-v|-vv|--all|--remotes|--list|--show-current|--verbose)$/.test(arg));
  }
  if (subcommand === "remote") return rest.length === 0 || (rest.length === 1 && rest[0] === "-v");
  if (subcommand === "tag" || subcommand === "stash" || subcommand === "worktree") {
    return subcommand === "tag" ? rest.length === 0 || /^(-l|--list)$/.test(rest[0]) : rest[0] === "list";
  }
  return false;
}

function safeSimpleCommand(words) {
  const [name, ...args] = words;
  if (SAFE_COMMANDS.has(name)) return true;
  // The commands below have options that write or run programs, so a file
  // named like one must not slip in through a glob. GNU long options may be
  // abbreviated.
  if (words.leadingGlob) return false;
  switch (name) {
    case "date":
      return args.every((arg) => /^(\+.*|-u|-R|-I[a-z]*)$/.test(arg));
    case "file":
      return !hasShort(args, "C") && !args.some((arg) => arg.startsWith("--c"));
    case "uniq":
      // A second operand is the output file.
      return args.every((arg) => arg.startsWith("-"));
    case "git":
      return safeGit(args);
    case "find":
      return !args.some((arg) => FIND_ACTIONS.test(arg));
    case "rg":
      // `--pre` runs a program on each file, `--hostname-bin` one for links.
      return !args.some((arg) => /^--(pre|hostname-bin)(=|$)/.test(arg));
    case "sort":
      return !hasShort(args, "o") && !args.some((arg) => /^--(o|co)/.test(arg));
    case "tree":
      return !hasShort(args, "oR");
    case "sed":
      // Printing line ranges only: sed scripts can write files and run commands.
      return (
        args[0] === "-n" &&
        /^(\d+|\$)(,(\d+|\$))?p$/.test(args[1] ?? "") &&
        !args.slice(2).some((arg) => arg.startsWith("-"))
      );
    default:
      return false;
  }
}

/** Whether every part of a shell command is known to only read. */
export function isReadOnlyCommand(command) {
  if (typeof command !== "string") return false;
  const commands = splitCommand(command);
  return commands !== null && commands.length > 0 && commands.every(safeSimpleCommand);
}

/** Why a tool call is blocked while planning; undefined when it may run. */
export function planBlockReason(toolName, input, annotations) {
  if (toolName === "bash") {
    return isReadOnlyCommand(input?.command)
      ? undefined
      : `Plan mode only runs shell commands known to be read-only, without redirection, variables or command substitution. Use the read tools instead, or put this command into the plan.`;
  }
  if (READ_ONLY_TOOLS.has(toolName) || TODEX_TOOL.test(toolName)) return undefined;
  if (SUBAGENT_TOOLS.has(toolName)) {
    return `Plan mode does not start subagents: they would not be read-only. Investigate directly.`;
  }
  if (annotations?.readOnlyHint === true) return undefined;
  return `Plan mode blocks "${toolName}" because it is not known to be read-only. Finish the plan and submit it with ${SUBMIT_TOOL} first.`;
}

export default function todexPlanExtension(pi) {
  let planning = false;

  // Only the submit tool comes and goes. Pi stores the active tools with the
  // session, so hiding `edit` and `write` would lose them for good when the
  // process stops while planning; they stay listed and are blocked instead.
  const setPlanning = (next) => {
    planning = next;
    const active = pi.getActiveTools();
    if (active.includes(SUBMIT_TOOL) === next) return;
    pi.setActiveTools(next ? [...active, SUBMIT_TOOL] : active.filter((name) => name !== SUBMIT_TOOL));
  };

  // A session whose last process stopped while planning.
  pi.on("session_start", async () => setPlanning(false));

  pi.registerCommand(COMMAND, {
    description: "Used by TodeX to turn plan mode on or off",
    handler: async (args) => {
      const mode = String(args ?? "").trim();
      if (mode === "on") setPlanning(true);
      else if (mode === "off") setPlanning(false);
    },
  });

  pi.registerTool({
    name: SUBMIT_TOOL,
    label: "Submit plan",
    description:
      "Submit the finished implementation plan to the user for approval and leave plan mode once they approve it. Only for plan mode.",
    parameters: {
      type: "object",
      properties: {
        plan: { type: "string", description: "The complete plan, as Markdown." },
      },
      required: ["plan"],
    },
    defaultActive: false,
    exposure: "model-only",
    execute: async (_toolCallId, params, signal, _onUpdate, ctx) => {
      if (!planning) throw new Error("Plan mode is off; there is no plan to approve.");
      const plan = String(params?.plan ?? "").trim();
      if (!plan) throw new Error("The plan is empty. Call the tool again with the complete plan.");
      const answer = await ctx.ui.editor(REVIEW_TITLE, plan, { signal });
      let decision;
      try {
        decision = JSON.parse(answer ?? "null");
      } catch {
        decision = null;
      }
      if (decision?.decision === "approve") {
        setPlanning(false);
        return {
          content: [
            {
              type: "text",
              text: "The user approved the plan. Plan mode is off: all tools are available again. Implement the approved plan now.",
            },
          ],
          details: { decision: "approve" },
        };
      }
      if (decision?.decision === "approve_later") {
        // The execute model could not be selected: nothing may be implemented
        // with the plan model, so the run ends here.
        return {
          content: [
            {
              type: "text",
              text: "The user approved the plan. Its implementation starts with the user's next message; do not start it now.",
            },
          ],
          details: { decision: "approve_later" },
          terminate: true,
        };
      }
      throw new Error(
        typeof decision?.message === "string" && decision.message
          ? decision.message
          : "The user did not approve the plan. Stay in plan mode and ask what they want changed.",
      );
    },
  });

  pi.on("tool_call", async (event) => {
    if (!planning) return undefined;
    const annotations = pi.getAllTools().find((tool) => tool.name === event.toolName)?.annotations;
    const reason = planBlockReason(event.toolName, event.input, annotations);
    return reason ? { block: true, reason } : undefined;
  });

  pi.on("before_agent_start", async (event, ctx) => {
    if (event.messageType === "custom") return undefined;
    // The instructions stay in the conversation; without this note a model
    // keeps planning after plan mode ended with no approval.
    if (!planning && !lastPlanMessage(ctx)?.details?.planning) return undefined;
    return {
      message: {
        customType: MESSAGE_TYPE,
        content: planning ? PLAN_INSTRUCTIONS : PLAN_ENDED,
        display: false,
        details: { planning },
      },
    };
  });
}

function lastPlanMessage(ctx) {
  return ctx.sessionManager
    .getBranch()
    .findLast((entry) => entry.type === "custom_message" && entry.customType === MESSAGE_TYPE);
}
