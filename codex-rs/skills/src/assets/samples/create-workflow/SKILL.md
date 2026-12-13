---
name: create-workflow
description: >
  Create a codex workflow: author a Rhai orchestration script (agents,
  phases, bounded parallel fan-out, verification panels), smoke-check one path
  with the workflow tool, save it as a named workflow, and offer a real run.
  Also the complete Rhai reference for workflow scripts: script shape, host API,
  dialect rules, and journal semantics. Use when the user wants to
  create/author/write a workflow, automate a multi-agent pipeline, or runs
  /create-workflow.
metadata:
  short-description: "Author a new multi-agent workflow"
---

# Create Workflow

Workflows are deterministic Rhai scripts that orchestrate subagents — `agent()`, `pipeline()`,`workflow()`,`parallel()`, `phase()`, `complete()` — run by the `workflow` tool. This file is both the authoring procedure and the complete language reference. The reference sections (Script shape onward) are what the `workflow` tool's description points at, and they apply to any script, whether or not it came from this procedure.

When you talk to the user about these `.rhai` files, call them "workflows," not "Rhai."

## Procedure

1. **Gather intent**, conversationally: what should it do, what fans out in parallel, what gets verified, what's the final artifact (a report? a structured result?), and roughly how many agents the user is comfortable spawning per run.
2. **Pick a name and scope** (same convention as skills):
   - Project: `<repo-root>/.codex/workflows/<name>.rhai` — this repo, shareable with teammates (the default inside a git repo).
   - User: `~/.codex/workflows/<name>.rhai` — all projects.
   - Name it with lowercase letters, digits, and hyphens (e.g. `review-changes`).
3. **Author the script.** Start from the example below and follow the reference sections that make up the rest of this file. The shape is: `let meta` header (pure literal) → schemas as constants → one section per phase. Keep agent prompts imperative and self-contained (see Pitfalls).
4. **Smoke-check one path.** Call the `workflow` tool with `{ script: "<rhai>", validate_only: true }` and representative `args`, and iterate until metadata, compilation, and that canned-host path all pass. This does not cover every branch or live dependency — see Iterating.
5. **Save** the smoke-checked script to the chosen path, creating the directory if needed. It's now runnable as `/<name>` or `/workflow <name> ...`. Note that `/workflows` is a run dashboard, not a catalog of saved definitions — the name shows up there once a run starts.
6. **Offer a real run** with representative args. It runs in the background and the user can watch it in `/workflows`. If they decline, stop here and say that only the path-specific smoke check ran.
7. **Report**: the file path, the smoke-check output and its limits, how to run it, and the maximum agent fan-out per run.

## Example: fan-out → adversarial verify → structured result

```rhai
let meta = #{
    name: "review-changes",
    description: "Review a diff across dimensions, adversarially verify each finding",
    phases: [
        #{ title: "Review", detail: "one reviewer per dimension" },
        #{ title: "Verify", detail: "one skeptic per finding" },
    ],
};

let findings_schema = #{
    "type": "object", "required": ["findings"],
    "properties": #{
        "findings": #{ "type": "array", "maxItems": 8, "items": #{
            "type": "object", "required": ["file", "issue"],
            "properties": #{
                "file": #{ "type": "string" },
                "issue": #{ "type": "string" },
            },
        }},
    },
};
let verdict_schema = #{
    "type": "object", "required": ["real", "reason", "evidence"],
    "properties": #{
        "real": #{ "type": "boolean" },
        "reason": #{ "type": "string" },
        "evidence": #{ "type": "string" },
    },
};

// Guard `args` itself first: property access on unit (`args.target` when no
// args were passed) is a runtime error, so the pause would never be reached.
let target = if args == () { () } else { args.target };
if target == () { pause("verification", "Pass args.target — the diff, branch, or path to review."); }

phase("Review");
let dimensions = ["correctness bugs", "error handling gaps", "performance problems"];
let jobs = [];
for d in dimensions {
    jobs.push(#{
        prompt: "Review " + target + " for " + d + ". Use inspect_path with path and optional contains "
            + "to inspect the actual code — do not answer from memory. Report at most 8 concrete "
            + "findings as {file, issue}; an empty list is a valid answer only after you have read the code.",
        label: "review:" + d,
        capability_mode: "read-only",
        output_schema: findings_schema,
    });
}
let results = parallel(jobs);

let findings = [];
for r in results {
    if r != () && r.success && r.output.findings != () {
        for f in r.output.findings { findings.push(f); }
    }
}
if findings.len() == 0 { complete(#{ summary: "No findings.", confirmed: [] }); }

phase("Verify");
let vjobs = [];
for f in findings {
    vjobs.push(#{
        prompt: "Adversarially verify this review finding by reading the shipped code: \""
            + f.issue + "\" in " + f.file + ". Set real=true only with concrete evidence you "
            + "independently inspected. Otherwise default real=false.",
        label: "verify:" + f.file,
        capability_mode: "read-only",
        output_schema: verdict_schema,
    });
}
let verdicts = parallel(vjobs);

let confirmed = [];
let i = 0;
for v in verdicts {
    if v != () && v.success && v.output.real == true
        && v.output.evidence != () && v.output.evidence != "" {
        confirmed.push(findings[i]);
    }
    i += 1;
}
log(confirmed.len().to_string() + "/" + findings.len().to_string() + " findings survived verification");
complete(#{ summary: confirmed.len().to_string() + " confirmed findings", confirmed: confirmed });
```

### Example: pipeline() — agent-backed stage chain over findings

`pipeline()` runs stages in fixed order on the script thread. The call itself does not spawn agents, so each stage that needs agent reasoning must call `agent()` explicitly. This example sends every item through three sequential agent stages: normalize, enrich, and score. Each stage receives the previous stage's structured output.

```rhai
let meta = #{
    name: "score-findings",
    description: "Normalize review findings, attach severity, compute a sortable score",
    phases: [ #{ title: "Score" } ],
};

let raw = if args == () { () } else { args.findings };
if raw == () { pause("verification", "Pass args.findings — the array from the review phase."); }

phase("Score");

let normalize_schema = #{
    "type": "object", "required": ["file", "issue", "index"],
    "properties": #{
        "file": #{ "type": "string" },
        "issue": #{ "type": "string" },
        "index": #{ "type": "integer" },
    },
};
let enrich_schema = #{
    "type": "object", "required": ["file", "issue", "index", "severity"],
    "properties": #{
        "file": #{ "type": "string" },
        "issue": #{ "type": "string" },
        "index": #{ "type": "integer" },
        "severity": #{ "type": "string" },
    },
};
let score_schema = #{
    "type": "object", "required": ["file", "issue", "severity", "score"],
    "properties": #{
        "file": #{ "type": "string" },
        "issue": #{ "type": "string" },
        "severity": #{ "type": "string" },
        "score": #{ "type": "integer" },
    },
};

let scored = pipeline(
    raw,
    // Stage 1: ask an agent to normalize one finding.
    |f, _orig, i| {
        let r = agent(
            "Normalize this review finding. Return only {file, issue, index}; "
                + "use \"<unknown>\" or \"\" for missing fields. Input: "
                + json_encode(f),
            #{
                label: "normalize:" + i.to_string(),
                capability_mode: "read-only",
                output_schema: normalize_schema,
            });
        if r != () && r.success && r.output != () {
            r.output
        } else {
            #{
                file: if f.file != () { f.file } else { "<unknown>" },
                issue: if f.issue != () { f.issue } else { "" },
                index: i,
            }
        }
    },
    // Stage 2: ask an agent to classify severity from the normalized finding.
    |n, _orig, i| {
        let r = agent(
            "Classify this finding as high, med, or low severity. Preserve file, "
                + "issue, and index. Return only the structured result. Input: "
                + json_encode(n),
            #{
                label: "enrich:" + i.to_string(),
                capability_mode: "read-only",
                output_schema: enrich_schema,
            });
        if r != () && r.success && r.output != () {
            r.output
        } else {
            #{
                file: n.file,
                issue: n.issue,
                index: n.index,
                severity: if n.issue.len() > 120 { "high" }
                           else if n.issue.len() > 40 { "med" }
                           else { "low" },
            }
        }
    },
    // Stage 3: ask an agent to calculate the sortable score.
    |e, _orig, i| {
        let r = agent(
            "Calculate a sortable integer score for this finding: high=100, "
                + "med=50, low=10, minus index as the tie-break. Preserve file, "
                + "issue, and severity. Return only the structured result. Input: "
                + json_encode(e),
            #{
                label: "score:" + i.to_string(),
                capability_mode: "read-only",
                output_schema: score_schema,
            });
        if r != () && r.success && r.output != () {
            r.output
        } else {
            #{
                file: e.file,
                issue: e.issue,
                severity: e.severity,
                score: if e.severity == "high" { 100 }
                        else if e.severity == "med" { 50 }
                        else { 10 } - e.index,
            }
        }
    }
);

log("scored " + scored.len().to_string() + " findings");
complete(#{ scored: scored });
```

Notes the example shows in action: stages thread `previous -> next`, `original` keeps the unmodified item available even after stage 1 reshapes it, `index` provides stable labels and tie-breaks, and each stage's `agent()` call is journaled normally. The chain still returns a results array in input order; it is sequential per item, not a `parallel()` fan-out. For more than 8 stages, pass them as an `Array` of `FnPtr` instead of positionally.

### Example: workflow() — call a saved workflow by name and use its result

`workflow(name, args)` resolves, compiles, and evaluates a saved workflow inline, binding `args` to its `args` variable and returning whatever its `complete(value)` produced. Use it to compose already-authored workflows without inlining their bodies. This parent runs the `score-findings` workflow above against each reviewer's findings and keeps the highest-scored set.

```rhai
let meta = #{
    name: "rank-reviewers",
    description: "Fan out reviewers, score each batch via score-findings, pick the best",
    phases: [
        #{ title: "Review", detail: "one reviewer per area" },
        #{ title: "Score",  detail: "delegate to score-findings workflow" },
        #{ title: "Pick" },
    ],
};

let target = if args == () { () } else { args.target };
if target == () { pause("verification", "Pass args.target — the diff or path to review."); }

phase("Review");
let areas = ["auth", "db", "ui"];
let rjobs = [];
for a in areas {
    rjobs.push(#{
        prompt: "Review " + target + " for " + a + " issues. Report findings as {file, issue}.",
        label: "review:" + a,
        capability_mode: "read-only",
        output_schema: #{ "type": "object", "required": ["findings"], "properties": #{
            "findings": #{ "type": "array", "items": #{ "type": "object", "required": ["file", "issue"] } },
        }},
    });
}
let rresults = parallel(rjobs);

phase("Score");
let best = ();
let best_score = -1;
for r in rresults {
    if r == () || !r.success || r.output.findings == () { continue; }
    // Delegate the normalize/enrich/score chain to the saved workflow.
    let scored = workflow("score-findings", #{ findings: r.output.findings });
    if scored == () || scored.scored == () { continue; }
    let total = 0;
    for s in scored.scored { total += s.score; }
    log(r.label + " scored " + total.to_string());
    if total > best_score {
        best_score = total;
        best = scored.scored;
    }
}

phase("Pick");
if best == () { complete(#{ summary: "No usable findings.", best: [] }); }
complete(#{ summary: "Best batch score " + best_score.to_string(), best: best });
```

Notes the example shows in action: `workflow("score-findings", #{ ... })` returns the child's `complete(...)` value as a Rhai map, so `scored.scored` reaches the field the child completed with; the child's `parallel()` and `agent()` calls share this run's `agent_budget`, so budget the whole call tree; the child's phases appear as `Score / Score` in the rail (parent phase title, then the child's own); and the child is referenced by name only — there's no way to pass a raw script string, so the child must already be saved under `.codex/workflows/score-findings.rhai` or `~/.codex/workflows/score-findings.rhai`.

### Example: ask_user() — collect a bounded decision before work starts

`ask_user()` presents one to four choice questions and returns a structured result. Use it when an answer changes the workflow's path; use `await_user()` only for an acknowledgement gate that does not need to carry a decision back into the script.

```rhai
let meta = #{
    name: "choose-release-checks",
    description: "Ask for release scope and required checks, then record the decision",
    phases: [
        #{ title: "Decide", detail: "collect release constraints" },
        #{ title: "Plan", detail: "record the chosen path" },
    ],
};

phase("Decide");
let decision = ask_user([
    #{
        question: "Which release scope should this workflow plan for?",
        options: [
            #{ label: "Focused", description: "Only the explicitly requested change." },
            #{ label: "Standard", description: "The change plus its direct regression surface." },
            #{ label: "Broad", description: "The wider release and integration surface." },
        ],
    },
    #{
        question: "Which checks are required before completion?",
        multi_select: true,
        options: [
            #{ label: "Unit tests", description: "Run the focused automated tests." },
            #{ label: "Typecheck", description: "Run static type validation." },
            #{ label: "Manual QA", description: "Perform a targeted interactive check." },
        ],
    },
]);

// The host may report chat_about_this, skip_interview, or cancelled with no
// usable answers. Do not invent a choice in those cases.
if decision.status != "answered" {
    complete(#{
        summary: "No release decision collected: " + decision.status,
        status: decision.status,
        scope: (),
        required_checks: [],
    });
}

let scope = ();
let required_checks = [];
for answer in decision.answers {
    // Question text is the stable correlation key: ask_user rejects duplicates.
    if answer.question == "Which release scope should this workflow plan for?"
        && answer.selected.len() > 0 {
        scope = answer.selected[0];
    }
    if answer.question == "Which checks are required before completion?" {
        required_checks = answer.selected;
    }
}

if scope == () {
    complete(#{
        summary: "The release scope was not selected.",
        status: "incomplete",
        scope: (),
        required_checks: required_checks,
    });
}

phase("Plan");
log("Planning a " + scope + " release with "
    + required_checks.len().to_string() + " required checks.");
complete(#{
    summary: "Release decision recorded.",
    status: "answered",
    scope: scope,
    required_checks: required_checks,
});
```

The argument is an array of one to four maps. Each map needs a non-empty, unique `question` and one to four options; every option needs a non-empty `label`, while `description` and `multi_select` are optional. The result is `#{ status, answers }`, where each answer has `question`, `selected` (an array of option labels), and optional `notes`. `status` is one of `answered`, `chat_about_this`, `skip_interview`, or `cancelled`. The call is journaled like other host calls, so a resumed run reuses its recorded response instead of presenting the same card again.

## Script shape

The first statement must be a pure-literal meta map — no variables, no function calls, nothing computed:

```rhai
let meta = #{
    name: "find-flaky-tests",
    description: "Find flaky tests and propose fixes",
    phases: [ #{ title: "Scan", detail: "Inspect CI logs" }, #{ title: "Fix" } ],
};
phase("Scan");
let r = agent("Find retry markers in CI logs; list the flaky tests.",
    #{ label: "scanner", capability_mode: "read-only" });
if r.success { complete(r.output); }
```

`meta.name` is lowercase letters, digits, and hyphens. `meta.phases` is optional, but any titles you list there should match the `phase()` calls in the body so the `/workflows` phase rail lines up (nothing enforces the match, so a typo just leaves the rail out of step). `when_to_use` is an optional string shown when workflows are listed.

## The dialect

- Maps are `#{ ... }`. Unit `()` is the null value, and `x != ()` is the existence check for anything optional.
- Quote JSON-Schema keys inside maps, because `type` is a Rhai keyword: `#{ "type": "object", "required": [...], "properties": #{ ... } }`.
- Reserved-but-unused identifiers fail with `'X' is a reserved keyword`: `shared`, `sync`, `async`, `await`, `spawn`, `go`, `thread`, `new`, `match`, `case`, `default`, `void`, `null`, `nil`, `exit`, `static`, `var`. Rename them (`shared` → `has_shared`).
- Every call blocks. `parallel()` is the only concurrency: it takes an array of option maps (no closures) and acts as a barrier — nothing downstream runs until the slowest job finishes. A run defaults to 128 logical agent calls, and callers may set `agent_budget` from 1 through 1,024. There's no lower concurrency throttle. Admission is atomic, so a panel that would cross the run cap launches none of its new jobs; leave headroom for later synthesis or verification when you size earlier panels. There's no way to race, stream, or time out a call.
- Build long strings (prompts) with `+=` statements. A single chained `+` expression eventually trips `Expression exceeds maximum complexity` once it gets long enough (a couple hundred `+` terms is plenty), so split it. Numbers need `.to_string()` when concatenated.
- `s[i]` yields a `char`, and field access on a `char` fails with `getter is not registered for type 'char'` — usually a sign you're treating a string as parsed JSON. Check `type_of(x)`, and slice with `s.sub_string(start, len)`.
- String mutators like `s.trim()` change `s` in place and return `()`, not the new string. So `x.trim() != ""` is always true, and `"p" + x.trim()` drops the text (a shipped workflow rendered rows of empty `"... uncertainty: "` exactly this way). Trim on its own line and then use `x`, or write a helper: `fn trimmed(s) { if type_of(s) == "string" { s.trim(); s } else { "" } }`.
- No regex — hand-roll the few string ops you need, or simplify (e.g. index-based labels).
- Functions take arguments by value, so return values instead of mutating across calls. `const X = 5;` works; maps and arrays stay mutable. Use plain `for` loops instead of `.map`/`.filter`.

## Host API

- `agent(prompt)` / `agent(prompt, opts)` → `#{ agent_id, success, output, cancelled, tokens_used, duration_ms }`. `output` is the agent's final text, or the schema-validated object when you set `output_schema` (a JSON Schema map). Opts: `label`, `phase`, `capability_mode` (`"read-only"` | `"read-write"` | `"execute"` | `"all"`), `output_schema`, `agent_type`, `model` (omit to inherit the session model), `isolation_worktree` (bool — gives the agent a private worktree but does not merge its edits back into the parent workspace), and `resume_from` (a prior `agent_id`). `fork_context` is for embedded built-ins only; inline, project, user, and saved scripts are rejected if they request it, so authored workflows must use self-contained prompts rather than lean on the parent conversation. Use isolation only when parallel agents need separate edits, and add an explicit select-and-apply step if any edit should reach the parent. Agent-level failure is data (`success: false`); infrastructure failure throws. Verification should fail closed on missing evidence, while optional advisory panels may fail open.
- `capability_mode` sets a ceiling on the tools available to a child. Choose `read-only` for `inspect_path` (path, optional literal contains filter and offset) and available viewing, planning or search tools. Choose `read-write` to also allow `apply_patch` without shell access. Choose `execute` for shell commands with read-only filesystem permissions and no patch tool. Choose `all` for the normal permitted tool set plus `inspect_path`. Model capabilities, approvals, sandbox and session policy still apply. Restricted modes exclude MCP, dynamic client tools and agent spawning.
- A role file can set `capability_mode`. The child receives the intersection of its role, the requested mode and any original mode from `resume_from`. Combining `read-write` with `execute` gives `read-only`. Omitting the mode on a new agent defaults to `all` within those limits. On resume the previous ceiling still applies. Legacy records without a stored mode resume as `read-only`.
- `parallel([#{ prompt: "...", label: "..." }, ...])` → results in input order, with a failed slot as `()` — filter before use. The whole panel is admitted as one unit against the run's `agent_budget`; if it would exceed the cap, it fails before any new child launches.
- `pipeline(items, stage1, ..., stageN)` runs a sequential stage chain over a list. The `pipeline()` call itself does not spawn agents, but a stage may call `agent()` explicitly when it needs agent reasoning. `items` is an array of any Rhai value; each `stageK` is a closure `|previous, original, index| -> next`. For every item, the engine calls `stage1(item, item, index)`, feeds that into `stage2(previous, item, index)`, and so on, returning the array of final per-item results in input order. `previous` is the prior stage's output (the original item for stage 1), `original` is the unmodified input item (handy when a stage transforms the shape and you still need the source's fields downstream), and `index` is a zero-based `INT`. Limits: at most 1,024 items per call, and at most 8 stage closures when passed positionally — pass more stages as a single `Array` of `FnPtr` (`pipeline(items, stages_array)`) and each element must be a function closure or it errors with `pipeline() stages must be function closures`. The closures run inline on the script thread and block until each stage returns; any nested `agent()` call is journaled normally. Use it for fixed-order per-item transformations or agent-backed stages; use `parallel()` when you need independent fan-out.
- `workflow(name, args?)` resolves a named, saved workflow (`<name>.rhai` under `.codex/workflows/` or `~/.codex/workflows/`), compiles and evaluates it inline with `args` bound to its `args` variable (`()` if omitted), and returns whatever the child's `complete(value)` produced as a `Dynamic`. The child's `meta` is not re-validated by the parent, but the child script must still start with a valid `let meta = #{...}` literal. Nesting is bounded: at most 8 levels deep, and the same workflow name cannot appear anywhere in the active call stack (direct or transitive) — re-entering it throws `workflow recursion detected: a -> b -> a`. Every host call the child makes shares the parent run's journal and agent budget, so a child's `parallel()` panel counts against the run's `agent_budget` exactly like the parent's. Phases inside a child are scoped as `parent / child-title` in the UI, so the `/workflows` rail stays readable. `workflow()` returns the child's completed value; if the child ends without `complete()` its return value is whatever its last expression evaluated to (usually `()`), so author children to always `complete(...)` explicitly. Workflows can launch other workflows this way — but you can't pass a raw Rhai script string; only a resolvable name. Inline the logic instead if you need to parameterize the child's script body.
- `phase(title)` groups the agents that follow it in the UI. `log(message)` emits a progress line to the user.
- `complete(value)` ends the run as a success, and the value becomes the run result (e.g. `complete(#{ path: p, report: text })`).
- `ask_user(questions)` presents 1–4 multiple-choice questions and returns `#{ status, answers }`. Each question is `#{ question, options, multi_select? }`; question text must be non-empty and unique, `options` has 1–4 `#{ label, description? }` maps, and option labels must be non-empty. Set `multi_select: true` to allow multiple selected labels. Each returned answer is `#{ question, selected, notes? }`; `status` is `answered`, `chat_about_this`, `skip_interview`, or `cancelled`. Branch on `status` before consuming answers, and correlate answers by their unique question text rather than assuming the host preserved array order. The call is journaled and replayed on resume.
- `await_user(kind, message)` pauses for the user; on resume the script continues past the gate (reset any streak counters right after it). Before adding one, reason about the user's intended level of autonomy and whether interrupting the workflow there is necessary; prefer fewer, meaningful gates, and ask one concise question if ambiguity would materially change the workflow's behavior.
- `pause(kind, message)` is like `await_user` but re-fires on every resume, so reserve it for conditions a resume can't change (e.g. missing `args`). A pause whose branch derives from journaled results re-fires forever — use `await_user` for "stop until the user resumes" gates.
- Pause kinds: `user`, `back_off`, `no_progress`, `verification`, `infra` (`verification` also accepts `blocked`, and `back_off` accepts `backoff`). None of `complete` / `await_user` / `pause` can be caught by try/catch.
- `budget()` → `#{ total, spent, reserved, remaining }`. `total` is the absolute logical-agent cap (default 128; explicit 1–1,024). Every live `agent()` and every item in a `parallel()` increments `spent` before launch; schema-correction retries and journal-replayed calls don't. A parallel panel is admitted atomically, so one that would cross the cap launches no new children. `reserved` is always `0`, and `remaining = total - spent`.
- `write_scratch_file(name, content)` → a stable run-relative artifact ID such as `scratch/report.md`; `read_scratch_file(name)` reads that flat per-run scratch entry back by its single-component `name`. The workflow UI/session owns resolving it to the stored file. Write reports here and `complete(#{ path: p, report: text })` so the pager renders the report.
- `git_diff_since(commit)` → diff text. `fingerprint(text)` → a stable hash (for stall detection). `json_encode(value)` → deterministic JSON text for quoting untrusted prompt data. `render_template(name, map)` → a built-in prompt template. Template substitution is plain replacement, so JSON-encode every untrusted objective, report, diff, gap, or source field before you interpolate it.
- `args` is the tool's `args` value, verbatim (`()` if absent). Prefer object fields (`args.query`).
- Workflows can launch other workflows **only by resolved name** via `workflow(name, args)` — there's no way to pass a raw Rhai script string to nest. To parameterize a child's body, either inline its logic into the parent or split it into a separately saved workflow and drive the variation through `args`.

## Determinism and journal resume

Control flow must derive only from `args` and host results. Wall-clock time and randomness aren't available and throw (`timestamp()`, `sleep()`, `exit()`), so pass timestamps in through `args` and vary parallel prompts by index rather than by chance.

The journal stores a host-call result only after that call returns. Resuming a same-process paused run with `resume_from_run_id` reuses those committed results and continues with live calls under the run's original immutable agent cap. A budget-limited run resumes only through the `workflow` tool with both `resume_from_run_id` and an `agent_budget` above its admitted count — a bare `/workflow resume <display-name>` can't raise the cap and is rejected. A run that was active when the process exited restores as terminal `Interrupted`, not resumable, because external effects have no stable cross-process invocation identity. And same-process resume is still not exactly-once for external effects: if an agent or tool changed something and the result wasn't committed before the pause, that call can run again — so make effectful steps idempotent, or inspect state before repeating them.

Keep structured run IDs internal in anything user-facing. Users identify a run by the session-unique display name shown in `/workflows` (for example `review-changes-2`). For ordinary pauses they can use `/workflow resume <display-name>`; for budget-limited runs, translate the display name to its run ID and call the `workflow` tool with a raised cap.

## Iterating

Every launch persists an editable script projection and returns `script_path`. To change a script, edit that copy, smoke-check it with `validate_only: true`, and launch the `script_path` as a new run. Resume always uses the original immutable script and args captured for that run, and the tool rejects a resume combined with `name`, `script`, or `script_path`.

`validate_only` checks metadata, compiles the full script, and executes the single path selected by your args and canned host results (`success: true`, with a small fixed output object). It catches errors reached on that path, but it doesn't enumerate branches, exercise live tools, prove schema handling for every agent output, or validate external side effects. So use representative args, guard every optional agent result, and offer a real run once the smoke check passes. Save reusable workflows to `.codex/workflows/<name>.rhai` and they become invocable by name. Remember `/workflows` lists live and retained runs after launch, not saved definitions.

## Patterns that work

- Build the fan-out's work-list the simplest deterministic way that's exactly right — a file walk, a fixed list in `args` — and spend agents on judgment (scanning, verifying), not on deciding scope. If an agent has to discover the work-list, treat its output as untrusted and re-filter it in plain Rhai against the invariant (e.g. keep only paths starting with `args.root`) before sharding. A discovery agent that reaches for `git log --all --name-only` can leak paths far outside the intended root; a plain directory walk can't.
- Plan, parallel fan-out, synthesize.
- Adversarial verification: independent skeptics prompted to refute. Missing, failed, or unusable verification is not a confirming vote — require concrete evidence before accepting a claim (see the bundled deep-research verifier).
- `pipeline()` chains closures over a list serially. Use it for fixed-order in-script transforms or agent-backed stages; a stage that needs an agent must call `agent()` itself, and that call is journaled normally. Use `parallel()` for independent fan-out.
- Loop until dry: keep spawning finders until two consecutive rounds surface nothing new, and fingerprint each round's findings to detect stalls.
- Vote panels: N skeptics per item in one flat `parallel()` (items × votes), regrouped by index arithmetic (`i / VOTES`, `i % VOTES`).
- Decide failure policy by purpose. Optional advice may fail open; a panel that's the proof gate must fail closed, so no usable evidence means the claim stays unverified.

## Pitfalls (each has actually happened)

- Terse agent prompts return garbage. A cold subagent told "Count the TODO comments" may answer `{"findings": []}` without running a single tool. Prompts must command tool use ("use grep/read_file", "read the code before answering") and spell out what a valid empty answer requires.
- Guard every agent output: `r != () && r.success && r.output.x != ()`. Failed `parallel()` slots are `()`; for an evidence gate, treat them as unverified rather than quietly dropping them from the denominator.
- meta is a pure literal — no variables or function calls inside `let meta = #{...}`. Keep any `meta.phases` titles in sync with the `phase()` calls so the dashboard rail lines up.
- `pause()` in a result-derived branch re-fires on every resume; use `await_user` for resumable human gates (see Host API above).
- Silent truncation reads as full coverage. When you enforce a cap (`MAX_*`), `log()` whatever got dropped.
- Agents don't enforce your invariants — scripts do. A scanner told "only under crates/codegen" will still report whatever its discovery step fed it. Every scoping rule the run depends on has to be a plain-Rhai check on agent output (a filter, or an assert-and-`log()` on drops), not just prompt text. A live run shipped ~50 out-of-scope findings this way.
- `pipeline()` stage arity is capped at 8 when passed positionally — `pipeline(items, s1, s2, ..., s8)`. For more stages, pass an `Array` of `FnPtr` (`pipeline(items, [s1, s2, ..., sN])`). A non-closure in that array throws `pipeline() stages must be function closures`, and `FnPtr` is the only accepted stage type — a map or string is rejected.
- `workflow(name, args)` shares the parent run's journal and `agent_budget`, so a child that fans out 40 agents leaves 40 fewer for the parent's later steps — budget the whole call tree, not just the top script. The same workflow name can't appear twice on the stack (even transitively: `a -> b -> a` throws), so mutual recursion between two saved workflows is rejected; restructure into one script or pass a flag through `args` instead.

## More examples on this machine

Past runs keep an editable script projection and journal under the session's `workflows/` directory; use the `script_path` the workflow tool returns. The `s` (save) action in `/workflows` is hidden for known built-ins and numbered duplicate handles — for those, choose a new unique name and save the edited copy explicitly. The journal holds committed host-call results, which is handy for debugging what came back, but it's not an exactly-once audit of external effects.
