# My reflections

Between the first commit and the tagged v0.2.2 release, 151.2 wall-clock hours passed. The repository ended up at 591 commits, 41 Rust crates, 1,116 Rust files, 562,176 lines of Rust, 80 Python verification scripts totaling 50,562 lines, and 57 Architecture Decision Records. Inside T3 Code, the rcmake project spanned 891 threads (116 top-level threads and 775 subagent threads) and 145,038 activity items.

The v0.2.2 release passes 27,953 of 27,953 upstream `Tests/RunCMake` cases (100.00 percent across Linux, macOS, and Windows), passes 10 of 10 pinned large C++ projects at strict L1 and L2 parity, hits 100.00 percent observed CMake configure parity across all 64 of 64 `vcpkg` shards (1,520 of 1,520 scored ports out of 2,621 inspected with zero mismatches, and 1,827 rcmake installs versus 1,812 for CMake), hits 55.00 percent strict L1 parity (44 of 80 oracle-green repositories) on a sealed 240-repository unseen holdout, survives 14,000,000 fuzz inputs with zero failures, and beats CMake 4.5.1 on all 40 benchmark cells we track.

## Contents

- [The token burn ledger and the real bill](#the-token-burn-ledger-and-the-real-bill)
- [WHAT THE FUCK, GROK?](#what-the-fuck-grok)
- [Churn vs burn across five delegation loops](#churn-vs-burn-across-five-delegation-loops)
- [SAME FAMILY REVIEW IS A SCAM](#same-family-review-is-a-scam)
- [Fun metrics from the week](#fun-metrics-from-the-week)
- [The workhorses, model by model](#the-workhorses-model-by-model)
  - [Gemini 4 Neon](#gemini-4-neon-132-threads-192112-estimate-528b-tokens)
  - [Claude Opus 5.5](#claude-opus-55-180-threads-429516-estimate-116b-tokens)
  - [GPT 6.2 Sol](#gpt-62-sol-524-threads-193669-estimate-684b-tokens)
  - [Claude Sonnet 5.5 and Haiku 5.5](#claude-sonnet-55-and-haiku-55)
- [The big and expensive models (Fable 5.2 and GPT 6.2 Astra)](#the-big-and-expensive-models-fable-52-and-gpt-62-astra)
- [Passing 27,953 tests is still not a release](#passing-27953-tests-is-still-not-a-release)
- [Five passes to kill every sub-1.0x benchmark](#five-passes-to-kill-every-sub-10x-benchmark)
- [OpenAI's cybersecurity paranoia and other weird model quirks](#openais-cybersecurity-paranoia-and-other-weird-model-quirks)
  - [Seven Daybreak false positives and a Thursday account warning](#seven-daybreak-false-positives-and-a-thursday-account-warning)
  - [Other weird habits and ecosystem quirks](#other-weird-habits-and-ecosystem-quirks)
- [What landed in each version](#what-landed-in-each-version)
- [T3 Code, pstack, and 16 GB of memory](#t3-code-pstack-and-16-gb-of-memory)
- [Outcome-led engineering](#outcome-led-engineering)
- [TLDR](#tldr)

## The token burn ledger and the real bill

A quick disclaimer on the usage numbers below. Every token count and dollar figure comes from T3 Code's built-in API-estimate tracker, so take them as rough estimates rather than an invoice. Two things push those numbers in opposite directions. Day 7 (Nov 29) is not finished updating yet, which pulls the total down a bit. I also ran a few lightweight tasks in the background during the week, which nudges the total up a bit. Those two effects should roughly cancel out, so treat the tables with a grain of salt.

Across the week, T3 Code tracked 24.6 billion processed tokens at an API-equivalent estimate of $8,718.12. Out of 24.6 billion processed tokens, 24 billion were cached input reads, 362 million were uncached input, 145 million were cache writes, and 108 million were output. That saved an estimated $85,308.36.

| Provider | Processed tokens | Share of tokens | API estimate | Share of cost |
| --- | --- | --- | --- | --- |
| Claude Code | 12.0B | 48.9% | $4,518.59 | 51.8% |
| Codex | 7.17B | 29.2% | $2,156.54 | 24.7% |
| Antigravity | 5.38B | 21.9% | $1,968.94 | 22.6% |
| Grok Build | 19.8M | <0.1% | $74.06 | 0.8% |
| Total | 24.6B | 100% | $8,718.12 | 100% |

![T3 Code weekly processed tokens across providers](../assets/reflections/t3-weekly-tokens.jpeg)

*T3 Code weekly processed tokens across providers (24.6B total, 24B cached input reads, $85,308.36 estimated cache savings).*

Here is the model-level breakdown from T3 Code's tracker.

| Model | Processed tokens | API estimate | Share of cost | Est. cost per 1M processed tokens |
| --- | --- | --- | --- | --- |
| claude-opus-5-5 (plus opus-5-5-high via Antigravity) | 11.6B | $4,295.16 | 49.3% | $0.37 |
| gpt-6.2-sol | 6.84B | $1,936.69 | 22.2% | $0.28 |
| gemini-4-neon (plus neon-high and 60.7M unpriced Antigravity tokens) | 5.28B | $1,921.12 | 22.0% | $0.37 |
| gpt-6.2-astra | 328M | $219.95 | 2.5% | $0.67 |
| claude-fable-5-2 | 169M | $211.03 | 2.4% | $1.25 |
| grok-4.7-build-fast (plus grok-4.7-build) | 19.8M | $74.06 | 0.8% | $3.74 |
| claude-sonnet-5-5 | 295M | $60.99 | 0.7% | $0.21 |
| claude-haiku-5-5 | 2.88M | $0.65 | <0.1% | $0.23 |

I ran the entire week on consumer subscriptions and got roughly 12x to 15x API leverage out of them.

- **Gemini Ultra ($200).** I started Day 1 (Nov 23) on Gemini Ultra (5x) and upgraded to Gemini Ultra (20x) on Day 3 (Nov 25). Varun also pushed the reset button twice during this run (both times, I was on the 5x plan). On Day 3 (Nov 25), the prompt caching rate for Neon was increased by 4.5 percent, "this means that you can complete 28% more tasks within quota". On Day 2 (Nov 24), there were some more improvements to AGY, "On Neon, it now consumes 12% less quota per task and finishes 17% faster!"
- **Claude Ultra.** I burned through 1 regular weekly reset and half a banked reset across the week (with one brief past-due billing hiccup on Day 5).
- **OpenAI Pro ($200 until Day 3, then $100 starting Day 3).** On OpenAI Pro $200, I had 1 regular reset plus 2 banked resets (roughly 250 percent of a weekly limit when I started) all expiring within a few hours on Day 2 (Nov 24). After torching that expiring bank in one giant Day 2 sprint, I renewed down to OpenAI Pro $100 starting Day 3 (Nov 25) and got a fresh quota there.
- **Grok.** Included free with my X subscription, which brings me to the dumbest line item on the whole receipt.

## WHAT THE FUCK, GROK?

If you have used T3 Code, you know it asks you to pick a utility model for tiny housekeeping jobs like automatically naming threads. Because I get Grok free with my X subscription, I pointed T3 Code's thread renamer at `grok-4.7-build-fast` and forgot about it.

That was the only job Grok did all week. 0 lines of Rust. 0 architecture plans. 0 bug fixes. 0 code reviews. Literally just inventing short titles for chat threads.

When I opened the usage dashboard at the end of the week, Grok Build had run 378 title-naming calls, processed 19.8 million tokens, and racked up $74.06 in API-equivalent cost ($68.62 on `grok-4.7-build-fast` plus $5.44 on `grok-4.7-build`). Yes, I know it was on `4.7-build-fast`, which carries a speed tax. Even so, it is just naming threads. At $3.74 per million processed tokens, Grok cost 18 times more per token than Claude Sonnet 5.5 ($0.21 per million) and more total money than Sonnet 5.5 ($74.06 versus $60.99) while processing 15 times fewer tokens. Sonnet 5.5 actually contributed to the project, more on that later.

![T3 Code model-by-model breakdown](../assets/reflections/t3-model-breakdown.jpeg)

*T3 Code model-by-model breakdown, with grok-4.7-build-fast ($68.62 on 17.7M tokens) sitting above claude-sonnet-5-5 ($60.99 on 295M tokens) just from renaming threads.*

## Churn vs burn across five delegation loops

Halfway through the week, I stopped looking at lines written and started tracking two numbers under `crates/` instead. Rust churn is Rust lines deleted divided by Rust lines added. Code survival is net surviving Rust lines divided by Rust lines added. Pairing those with the daily API estimate and the share of Rust commits spent fixing earlier commits gives us some interesting numbers.

On Day 2 (Nov 24), because those 250 percent equivalent weekly Codex limits were expiring in hours, I ran `gpt-6.2-sol` on ultrafast as the primary builder and reviewer for that one day only. T3 Code's speed breakdown even shows the scar, with $639.42 burned on Ultrafast and $519.41 on Fast across the week, and Codex alone spiked to $984.45 on Day 2 (Nov 24). That single day spawned 202 Sol threads out of 233 total threads, landed 150 commits, peaked at 45 commits in 58 minutes, and added 194,050 lines of Rust.

It also deleted 53,356 lines of Rust the very same day. Daily churn jumped from 0.06 on Day 1 (Nov 23) to 0.27 on Day 2 (Nov 24). Code survival plunged to 72.5 percent. Out of 132 Rust commits that day, 77 (58.3 percent) were fixes. Nine minutes before the 45-commit burst even ended, the repo kicked off its longest fix streak of the entire week, landing 10 consecutive fix commits in 42 minutes just to clean up the wake.

Across seven days, I ran five distinct team setups. Separating the git log by exact roles shows how much the loop mattered.

| Era and days | Orchestrator | Builders | Reviewers and auditors | Rust commits | Rust fix commits | Rust added | Rust deleted | Churn | Survival |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Loop A, Day 1 (Nov 23), M0 to M4 | Gemini 4 Neon (hands-on) | GPT 6.2 Sol heavy, Opus 5.5 and Astra arch | GPT 6.2 Sol and Neon check-ins | 100 | 33 (33.0%) | 136,381 | 8,179 | 0.06 | 94.0% |
| Loop B, Day 2 (Nov 24), 250% expiring Codex blitz | Gemini 4 Neon (hands-on) | GPT 6.2 Sol on ultrafast (202 Sol threads) | GPT 6.2 Sol (same-family) | 132 | 77 (58.3%) | 194,050 | 53,356 | 0.27 | 72.5% |
| Loop C, Days 3 to 4 (Nov 25 to 26, to v0.1.0) | Gemini 4 Neon (hands-on) | Opus 5.5 and GPT 6.2 Sol | GPT 6.2 Sol (mixed same and cross-family) | 170 | 90 (52.9%) | 141,268 | 32,603 | 0.23 | 76.9% |
| Loop D, Days 4 to 5 (Nov 26 to 27, v0.2.0 and v0.2.1) | Gemini 4 Neon (orchestrator and builder) | Gemini 4 Neon primary, Opus 5.5 secondary | GPT 6.2 Sol strictly reviews, blueprints, and tests | 21 | 5 (23.8%) | 117,140 | 10,444 | 0.09 | 91.1% |
| Loop E, Days 6 to 7 (Nov 28 to 29, v0.2.2) | Gemini 4 Neon xhigh (strictly pure orchestrator) | Neon and Opus 5.5 primary, plus Sol on late polish waves (rotated around quota resets) | Always cross-family (Sol reviewing Neon and Opus, Opus reviewing Sol), plus two 5-model passes | 27 | 15 (55.6%) | 86,241 | 7,762 | 0.09 | 91.0% |

Now line that up against the daily dollar burn from T3 Code.

| Day (date) | API estimate | Tokens | Codex | Claude Code | Antigravity | Grok | Net Rust lines | API cost per 1k surviving lines |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Day 1 (Nov 23) | $2,503.81 | 7.06B | $675.44 | $1,648.52 | $152.66 | $27.19 | 128,202 | $19.53 |
| Day 2 (Nov 24) | $1,979.82 | 5.79B | $984.45 | $645.17 | $321.11 | $29.09 | 140,694 | $14.07 |
| Day 3 (Nov 25) | $1,396.74 | 3.96B | $336.56 | $875.52 | $170.03 | $14.63 | 56,761 | $24.61 |
| Day 4 (Nov 26) | $1,067.64 | 3.21B | $108.81 | $428.73 | $528.09 | $2.01 | 77,883 | $13.71 |
| Day 5 (Nov 27) | $450.61 | 1.24B | $12.78 | $173.14 | $263.94 | $0.75 | 80,717 | $5.58 |
| Day 6 (Nov 28) | $1,055.05 | 2.60B | $2.48 | $593.98 | $458.22 | $0.38 | 71,737 | $14.71 |
| Day 7 (Nov 29, partial) | $264.45 | 728M | $36.01 | $153.54 | $74.89 | $0.00 | 6,742 | $39.22 |

One quick sanity note on Day 6 (Nov 28). Codex shows only $2.48 there even though 69 Sol review and triage threads ran that day, which is almost certainly tracker lag or a logging error rather than actual compute cost.

![T3 Code daily API-equivalent cost curve](../assets/reflections/t3-daily-cost.jpeg)

*T3 Code daily API-equivalent cost curve ($8,718.12 total), showing Codex peaking at $984.45 on Day 2 (Nov 24) and dropping to $12.78 on Day 5 (Nov 27) under Loop D.*

Even with that caveat, on Day 2 (Nov 24), I torched $1,979.82 ($984.45 on Codex alone) for 0.27 churn, 58.3 percent fix commits, and $14.07 per 1,000 surviving lines of Rust. On Day 5 (Nov 27), right after flipping to Loop D (Neon and Opus building, Sol strictly auditing blueprints and reviewing), total API spend dropped to $450.61 and Codex's bill fell to $12.78. For that $12.78, Sol audited our design blueprints before code existed, caught 28 high-severity flaws up front plus 36 post-code edge cases, and helped ship 80,717 net surviving lines of Rust (all of v0.2.0's replay, ccmake, `--debugger`, explain, diff-config, fmt, lint, verify, doctor, and CPack installers) at $5.58 per 1,000 surviving lines, 0.09 churn, and zero P0 bugs.

## SAME FAMILY REVIEW IS A SCAM

This has already been said a lot, but on Day 2 to burn tokens I let GPT 6.2 Sol both review and write the code. When Sol wrote code and Sol reviewed it, both passes shared the same blind spots and let sloppy shortcuts through, which triggered a 14,556-line teardown refactor on Day 2 (`81569935`) and an expensive $24.61-per-1k-lines cleanup slog on Day 3. Cross-family review with pre-code blueprint audits cut churn in half and cut cost per surviving line by more than half.

Then on Day 6 (Nov 28), I made one more shift for v0.2.2. My earlier main thread had dragged on for 360 turns and 11,495 items because Neon was orchestrating and editing code in the same window. For Loop E, I opened a clean Neon xhigh thread and banned it from touching a single Rust file or running Cargo directly. It became a pure orchestrator. Even while hunting down the hardest final 0.7 percent of three-OS RunCMake bugs (where most commits are small fixes by nature), Loop E held churn flat at 0.09 and code survival at 91.0 percent.

Loop E was not even a rigid lineup. I rotated builders twice mid-flight around real subscription limits. On Day 6 at 18:12 UTC, I told the orchestrator to switch primary building onto Opus 5.5 so I could use up the last few hours before my banked Claude reset expired. Then at 01:12 UTC on Day 7, once Claude reset back to 100 percent, I went back to normal routing, and GPT 6.2 Sol actually stepped back into building the final polish waves (Waves 8C through 13) and running the release scorecard while Opus 5.5 cross-reviewed Sol. Churn still stayed at 0.09. Sol was never banned from writing Rust. It just needed a model from a different family reading its diffs.

## Fun metrics from the week

| Metric | Measured value | Translation |
| --- | --- | --- |
| Overall API cost per surviving Rust line | 1.55 cents ($155 per 10k lines) | 43,759 processed tokens per surviving line of Rust |
| Prompt-cache bailout | $85,308.36 saved | 97.6 percent of processed tokens were cache reads |
| The no-sleep UTC clock | 24 of 24 UTC hours active (7 to 73 commits per hour) | 3,718 surviving Rust lines per hour, or 62 lines a minute for 6.3 straight days |
| Peak blitz versus hangover | 45 commits in 58 min, then 10 fix commits in 42 min | The exact visual signature of burning expiring ultrafast credits |
| Explicit git revert count | 0 across 591 commits | Never rolled back a commit, just pushed forward through fixes |
| Single audited unsafe exception | 1 file, 426 of 562,176 Rust lines (0.08 percent) | Windows Ninja pipe inheritance broke pure safe Rust on the last 0.02 percent of RunCMake |
| vcpkg install scoreboard | 1,827 rcmake vs 1,812 CMake (64 of 64 shards) | 1,520 of 1,520 configure parity across 2,621 inspected ports, and rcmake installed 15 more ports than upstream CMake |
| Biggest single-commit deletion | -14,556 Rust lines (81569935, Day 2) | Ripping out early scaffolding and splitting 1,000-line files |
| Biggest single-commit landing | +21,532 Rust lines (4851c305, Day 5) | Clean Loop D merge of explain, diff-config, fmt, lint, and LSP |
| Grok title-naming tax | $74.06 for 378 titles (~20 cents a title) | Cost more than Sonnet 5.5 on 15 times fewer tokens |
| Daybreak false-positive rate (in detail below) | 7 of 7 failed Sol threads (100 percent) | Every hard Codex crash was OpenAI's cyber filter panicking over CMake |
| The 12-red-push penalty | 12 consecutive red CI runs on early v0.2.0 | Neon and Opus verified on macOS and forgot Linux and Windows `#[cfg]` gates |
| Closest brush with disk death | 253 MiB free on internal SSD (Day 6) | `target/debug` (22 GiB), benchmark trees, and an `xctrace` bundle killed two orchestrator turns |
| Chatter-to-work index (items per thread) | Astra 56.0, Fable 84.3, Sol 105.9, Opus 223.7, Neon 341.0 | How chatty and tool-heavy each model gets per task |
| Hotspot hall of fame | `cli/src/lib.rs` (50 edits), `generate.rs` (47), `eval/src/lib.rs` (41) | The files every wave had to touch |

## The workhorses, model by model

### Gemini 4 Neon (132 threads, $1,921.12 estimate, 5.28B tokens)

Neon ran the entire operation. It held all three main orchestrator threads (Oracle Bootstrap at 2,790 items, the first main thread at 11,495 items across 360 turns, and v0.2.2 Release Orchestrator at 1,921 items) plus a separate side chat I used to compute git churn, monitor RAM, check live progress, and poke the main thread when needed.

As an orchestrator, Neon was great at partitioning 41 crates into disjoint worktrees, enforcing the 16 GB RAM two-Cargo-slot ceiling, and rerouting work automatically when another provider broke. As a builder, Neon handled CLI ergonomics, ccmake, CPack installers, `rcmake-lsp`, the zero-server WASM playground, the static site (two of the three largest subagent threads were Neon polishing the site at 3,567 and 2,855 items), and every doc rewrite once I fed it my writing and pstack-unslop skills.

Its main flaw was context rot when it tried to orchestrate and code in the same 360-turn thread. Locking Neon xhigh into a pure orchestrator role on Day 6 fixed that overnight.

### Claude Opus 5.5 (180 threads, $4,295.16 estimate, 11.6B tokens)

Opus was the co-star of the show, accounting for nearly half the total API estimate, and it earned it on the hardest stateful code in the repo. It averaged 223.7 activity items per thread, more than twice Sol's 105.9, because it read deeply before touching code. I gave Opus the subsystems where one subtle bug breaks everything, including setup-checkpoint incremental replay, the DAP debugger server and Windows named-pipe IOCP transport, resolver and File API codemodel v2.12 parity, the 941-item cold write-tax profiling thread that killed our last sub-1.0x benchmark rows, and the 20-scenario 679-check black-box differential suite.

Opus's best single thread was not even Rust. On Day 4 (Nov 26), I told Opus to act like a cynical, buzzkill skeptic. It immediately caught that `bench_eval.py` was inheriting `HOME` and hitting the warm probe cache during "cold" runs, shredded an 860-line precomputed fallback left inside `site/wasm-adapter.js`, and killed our sloppy use of the phrase "clean-room" for LLM-written code. Giving the same model a totally different personality for audits instead of leaving it in helpful builder mode worked surprisingly well.

### GPT 6.2 Sol (524 threads, $1,936.69 estimate, 6.84B tokens)

Sol ran 58.8 percent of all project threads at the lowest workhorse price ($0.28 per million processed tokens). As a solo ultrafast builder reviewing its own family on Day 2, it generated huge volume and huge churn. As a read-only blueprint auditor, cross-family code reviewer, and adversarial test author on Days 4 to 7, it was lethal. On v0.2.2 Check #2 alone, Sol caught a post-check TOCTOU window in Windows `--hermetic=strict`, credential URLs and `V2Token` camelCase strings leaking past `secret.rs`, symlinked parent directories in `build_daemon.rs`, and default Windows named-pipe permissions on `--debugger`. When it came back to build the late v0.2.2 polish waves under Opus review, it landed them cleanly too. Excellent reviewer model.

### Claude Sonnet 5.5 and Haiku 5.5

Used strictly for web search queries and light helper lookups. Sonnet 5.5 ran our Day 6 four-model sweep of real CMake complaints on GitLab, Reddit, and Hacker News, which turned directly into three shipped native features under ADR-054 (`rcmake preset show`, `rcmake explain --targets`, and unique-match unused `-D` typo hints). Three shipped developer features for $60.99, compared to Grok charging $74.06 to name 378 chat tabs.

## The big and expensive models (Fable 5.2 and GPT 6.2 Astra)

I brought in `claude-fable-5-2` ($211.03 on 169M tokens across just 6 threads, roughly $35 a thread at $1.25 per million processed tokens) and `gpt-6.2-astra` ($219.95 on 328M tokens across 21 threads, about $10.50 a thread at $0.67 per million) with the assumption that they are the big, expensive reasoning models, so surely they will dream up smarter architectures than the everyday workhorses.

**GPT 6.2 Astra (21 threads, 7 architecture or performance blueprints and 14 deep soundness audits).** Almost every soundness veto and bug diagnosis Astra made landed cleanly. Its best hit was a 4-minute-50-second read-only audit of our Phase 2 replay blueprint on Day 4 (Nov 26) that opened with five words, "Keep the current replay gates," proving that cold configures can run toolchains twice, warm configures run them through `CMakeSystem.cmake`, and replay could drop source registration order. On Day 6 (Nov 28), Astra also caught that our own `diag_ab.py` benchmark script was passing a directory path into `RCMAKE_PROBE_CACHE` instead of `RCMAKE_PROBE_CACHE_DIR`, silently turning the cache off during diagnostics.

**Where Opus and Neon beat Astra.** Astra is painfully conservative as an architect. When asked to design an ambitious feature, it prefers keeping old safety gates or proposing tiny defensive slices. When we actually had to design and land complex multi-crate architecture end to end (like sound setup-checkpoint replay, Windows ccmake, named-pipe DAP, or locking all six ADRs from ADR-049 through ADR-054 in one shot), Opus 5.5 and Neon produced far stronger, more complete system designs and actually built them.

**Claude Fable 5.2 (6 threads, all 6 independent release reviews).** I actually banned Fable on Day 1 for normal use, then put it on the five-model panel starting Day 4. Every single one of its 6 reviews landed real bugs that the builders had gone nose-blind to. In v0.1.0, Fable actually ran the staged binary like a normal C++ user and proved native mode was slower than `--no-probe-cache` because `RCMAKE_CACHE_DIR` was silently writing zero files. In v0.2.0, purely from reading code, it caught `rcmake verify` copying `.git` under a 64 MiB single-file limit (crashing on any real Git packfile), `rcmake fmt` reformatting vendored submodules, and a drift warning suggesting `rcmake --fresh` without telling users it wipes all `-D` flags. In v0.2.2 Check #2, Fable caught a brand-new regression created by our Check #1 fixes, proving that Homebrew's `brew --prefix` computes its prefix from `$0` so canonicalizing a symlinked `brew` during prefetch poisoned the cache.

**Where Opus and Neon beat Fable.** At $35 per review thread and 3.4 times the per-token cost of Opus and Neon, Fable makes zero sense for architecture or building. It never shipped a crate and never had to live inside the 41-crate dependency graph. Its superpower was showing up late, annoyed, and completely detached from sunk cost, spotting ugly real-world bugs in ten minutes flat.

My takeaway is to not pay big-model prices hoping for grand architectural masterpieces. Use Astra to veto broken invariants before you code, and use Fable as a grumpy senior engineer trying to break your release candidate five minutes before you tag it.

## Passing 27,953 tests is still not a release

Even after v0.2.2 hit 27,953 of 27,953 on three-OS `Tests/RunCMake`, the two five-model release checks still found real bugs that would have broken users or release automation on day one.

Check #1 caught three guaranteed release-day failures before we ever tagged. `scripts/dist.sh --verify-extracted` skipped Windows `ccmake.exe` even though `release.yml` packaged it, `verify_release_receipts.py` hardcoded 367 Windows suites after `FindPkgConfig` moved to POSIX-only (making it 366), and `test_site_seo.py` still hardcoded `0.2.1`. Sol also caught a Windows `--hermetic=strict` sibling `.exe` search bypass, and Opus caught `rcmake-gen-ninja` skipping MSVC instrumented rules under non-Windows hosts like Wine.

Check #2, run after landing all of Check #1's fixes, still caught engine blockers. Astra caught that `NMake Makefiles` was not capturing MSVC `/showIncludes` header dependencies for incremental rebuilds and that `@<<` skipped response-file splitting on Windows link lines over 32 KiB. That was on top of Fable's `brew --prefix` regression from Check #1 and Sol's security catches above.

Even the fix wave needed a reviewer. When Opus 5.5 cross-reviewed Sol's Check #2 fixes, Opus caught that rejecting non-regular `Input::File` handles under hard deadlines broke `execute_process(INPUT_FILE /dev/null)` inside `try_compile`, which real modules like `FindMatlab` rely on. Passing every upstream test is a floor, not a ship check.

## Five passes to kill every sub-1.0x benchmark

Coming out of v0.2.1, 10 of our 40 tracked benchmark cells were still slower than CMake 4.5.1, including empty-cache `nlohmann/json` at 0.65x, `protobuf` incremental leaf at 0.76x, `zlib` at 0.83x, `-P` variable expansion at 0.88x, and `qtbase` warm at 0.90x. Getting that count from 10 down to 5, then 1, then 0 took five full passes and a few humbling lessons in actually measuring instead of guessing.

**Opus's C interposer.** Empty-cache `fmt` was running at 1.43x in `readonly` mode (906 ms) but dropping to 1.02x in `readwrite` mode (1,263 ms). Instead of guessing, Opus 5.5 wrote a small C interposer to trace the exact filesystem calls and proved 357 ms was vanishing purely inside the cold-miss write, journal, and publish path (and 2.84 seconds on `llvm-project`).

**The `P5-1` boomerang.** Pass 5 proposed deferring prefetch and evidence collection until after evaluation (`P5-1`). It sounded clean and clever on paper. Controlled timing runs proved it serialized 306 to 666 ms of publisher work after generation instead of overlapping evaluation, dragging cold runs right back down to 0.82x to 0.85x. Reverting only `P5-1` while keeping `P5-2` through `P5-8` snapped every cell straight to 1.17x to 1.37x, with the large C++ giants averaging 1.25x cold, 1.72x warm probe, and 1.50x incremental leaf (and the synthetic warm probe hitting 7.16x).

**The `ganak` ghost spike.** Benchmark Pass 3 suddenly printed three mystery regressions on what was supposed to be a quiet zero-Cargo Mac. Before anyone started ripping up Rust code, Neon checked system load and caught an unrelated background process (`ganak` crunching on `/Volumes/Extreme Pro`, plus `fseventsd`) driving load average to 16.55 right through the middle of the run. Always check `uptime` before blaming your compiler.

## OpenAI's cybersecurity paranoia and other weird model quirks

### Seven Daybreak false positives and a Thursday account warning

Every single one of GPT 6.2 Sol's 7 hard thread failures all week (7 of 7, 100 percent) was the exact same false positive from OpenAI's cybersecurity classifier, aborting mid-turn with "This content was flagged for possible cybersecurity risk... apply for Daybreak access before retrying." It even got bad enough that on Thursday, Day 4 (Nov 26), OpenAI sent an actual warning on my account about detecting suspicious cyber activity.

Here is the exact score on how we got around all 7 Daybreak hits across 6 tasks.

- **Rephrasing the prompt worked on Sol (2 times).** On Day 2 (Nov 24), `M4-W1-F` ("Implement All 9 Safe-Rust Fuzzing Surfaces") died after 65 seconds. Two minutes later Neon changed the title to "Implement All 9 Property-Based Parser Test Surfaces" and Sol finished it without a peep. On Thursday, Day 4 (Nov 26), `Sol-Review-Phase2-D1D2` tripped reviewing CPack installers. Neon reworded and relaunched it eight minutes later as `Sol-Review-Phase2-D1D2-v2`, and Sol completed it cleanly.
- **Rephrasing failed on Sol and fell back to Neon (1 task, 2 hits).** On Day 2 (Nov 24), `M6-DiffFuzz` ("oracle diff fuzzer") tripped Daybreak. Four minutes later Neon scrubbed the word "fuzzer" and relaunched it as `M6-PropTest` ("oracle property-based conformance tester"). Sol wrote 713 lines of Python into its worktree and then got killed by Daybreak a second time mid-run. Gemini 4 Neon harvested the written files from the worktree and finished running the suite itself.
- **Rerouted straight to another model (3 times).** On Day 3 (Nov 25), both `Sol-Review-Reliability-Determinism` (34-crate reliability audit) and `Sol-Audit-Fetch-Json-FileLock-CPS` (HTTP and Git download audit) tripped Daybreak. Neon stopped arguing with OpenAI's classifier and routed both straight to Claude Opus 5.5, which finished both cleanly. On Thursday, Day 4 (Nov 26), `Sol-Review-SlotB-Q` tripped while reviewing Opus's compiler-binary hashing code, so Gemini 4 Neon stepped in and finished the cross-review directly.

### Other weird habits and ecosystem quirks

**Opus's `[reasoning_extraction]` wipeout at tool call 180.** On Day 6 (Nov 28), Opus 5.5 worked for 19.5 minutes and 180 tool calls implementing Unix signal guards (`guard_and_flush`) for CMake Instrumentation. Right at the finish line, Anthropic's safeguard killed the turn with `Details: [reasoning_extraction]`.

**Opus's macOS `timeout` amnesia.** At least four separate Opus subagents reflexively wrapped Cargo commands in Linux's `timeout` binary on macOS, watched it fail, wrote an earnest note like "timeout does not exist on this Mac, so clippy did not really run," and re-ran cleanly. Then the next fresh Opus thread spawned two hours later and did it all over again.

**The 540-syscall clang hashing tax.** When I pushed back on Day 4 because cold configures were slower than CMake, Neon profiled a three-line `CMakeLists.txt` and found our own probe cache adding 480 milliseconds to every run. `hash_file` was reading Apple's 119 MB clang binary in 256 KiB slices via a helper that called `open`, `lseek`, `read`, and `close` on every chunk (540 open-close cycles per configure), using software SHA-256 without hardware asm, and re-hashing clang on warm runs too.

**The single audited `unsafe` file (ADR-056).** Workspace-wide `#![forbid(unsafe_code)]` survived 561,750 lines of Rust until the final two Windows `RunCMake.InstrumentationMakeProgram` cases broke it. PowerShell `Get-CimInstance` timed out at 10 seconds under filtered `LOCALAPPDATA`, and Rust's `std::process::Command` inherited Ninja's output pipe into the detached instrumentation collector so Ninja waited forever for EOF while the collector waited for Ninja to exit. We isolated the Win32 `CreateToolhelp32Snapshot`, `GetProcessTimes`, and `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` calls into one 426-line Windows-only file (`crates/rcmake-winproc/src/ffi.rs`) and taught `tools/measure/licence_scan.py` to reject `unsafe` everywhere else. During the cross-model audit of that file, Sol caught actual `Box<[HANDLE]>` aliasing undefined behavior where moving the `Box` invalidated the pointer stored by `UpdateProcThreadAttribute`, replacing it with a stack-pinned `HandleListAttribute` checked by the borrow checker.

**Neon's quirks.** On xhigh, Neon's own Check #2 prompt told reviewers not to read `tools/corpus/unseen.toml` and `holdout_eval.py`. Fable 5.2 dryly added a minor finding pointing out neither file exists in git, and that it applied the no-read rule to the real `conformance/corpus/unseen.toml` instead.

**Windows CI and upstream CMake quirks.** Sol caught before push that Chocolatey rejects `pkgconfiglite` because it downloads over plain HTTP without a checksum, which would have aborted all six Windows RunCMake shards before a single test ran. On the same runners, `.NET SDK 9.0.321` crashed upstream CMake 4.5.1 itself on `VsDotnetSdk` under MSBuild 17.14 (`MSB4018`) even while our toy `Ping` probe passed. Even better, upstream CMake 4.5.1's own `FindPkgConfig_IMPORTED_TARGET.cmake` hardcodes `libcmakeinternalfakepackage2.a` on line 80, so upstream CMake itself cannot pass that test under MSVC. Meanwhile on Linux `vcpkg`, our custom KWSys regex engine hit its 50-million-step budget cliff on OpenBLAS's 11-branch build-log regex until a multi-alternative prefilter dropped OpenBLAS 0.3.29 from timing out in v0.2.1 to passing in two minutes.

## What landed in each version

**v0.1.0 on Day 4 (Nov 26), 530 commits, 35 crates, 377,001 lines of Rust, 38 ADRs.** Built the full safe-Rust engine over `rcmake_host::Host` (`PureHost` and `NativeHost`), custom KWSys regex, expression evaluator, all 133 commands, 227 policies, Presets v13, SARIF 2.1.0, File API codemodel v2.12, CPS 0.15.0, SPDX 3.0.1 SBOM, Ninja, Ninja Multi-Config, Unix Makefiles, Xcode, Visual Studio 17 and 18, ctest, cpack archives plus DEB, RPM, Bundle, and DragNDrop, C++20 modules, Fortran, Qt AUTOGEN, probe cache, initial replay, FetchContent lockfiles, `rcmake-json` replacing `serde_json`, `rcmake explain`, `--profile`, `--hermetic`, `rcmake-lsp`, and the browser WASM playground. Linux RunCMake hit 99.35 percent, while large C++ projects sat at 0 of 10 strict L1 (1 of 10 L2) and the blind holdout sat at 0 of 74.

**v0.2.0 on Day 5 (Nov 27), 550 commits, 39 crates, 470,335 lines of Rust, 47 ADRs.** Closed almost every v0.1.0 gap in one Loop D push. Added sound setup-checkpoint replay that stays safe under vcpkg toolchains, presets, `-C`, and `PreLoad.cmake` (ADR-039), pure-Rust Unix ccmake, Unix `--debugger` DAP server, remaining CPack installers (`productbuild`, NSIS, NSIS64, WIX v3 and v4, IFW), hardened CUDA, HIP, and Swift lowering, expanded `rcmake explain` (`--find`, `--eval`, `--dep`), `rcmake diff-config` (working on official CMake build dirs too), lossless `rcmake fmt` and 8-rule `rcmake lint` wired into `rcmake-lsp`, isolated `rcmake verify`, multi-config `compile_commands.json`, `rcmake doctor` drift detection, and portable probe-cache archives. Large projects jumped to 7 of 10 L2 and the blind holdout rose to 26.87 percent (18 of 67).

**v0.2.1 on Day 6 (Nov 28), 557 commits, 40 crates, 483,697 lines of Rust, 48 ADRs.** Added speculative parallel probe lookahead, in-memory `try_compile` prelude cache, `MemoHost` and `FindDirCache` reuse, File API `BacktraceGraph` parity, LZSS compression for the LSP catalog (trimming nearly 900 KiB off the binary), and the tiny safe-Rust `rcmake-shim` launcher (ADR-048) that slashed the Windows ZIP archive by 73.5 percent from 52.61 MiB to 13.94 MiB. Reached 10 of 10 large projects at strict L2, 2 of 2 Conan parity, 97.32 percent across 64 vcpkg shards (1,488 of 1,529 scored CMake ports), and 39.24 percent (31 of 79) on the blind holdout.

**v0.2.2 on Day 7 (Nov 29), 591 commits, 41 crates, 562,176 lines of Rust, 57 ADRs.** Added Windows ccmake (ADR-049), Windows named-pipe IOCP `--debugger` DAP transport (ADR-050), portable cross-machine `diff-config --save` snapshots (ADR-051), Homebrew, Scoop, WinGet, and `cargo install` packaging (ADR-052), native `NMake Makefiles` (ADR-053), top wishlist wins (`rcmake preset show`, `rcmake explain --targets`, unused `-D` typo hints, ADR-054), Windows code page conversion through `encoding_rs` (ADR-055), the single audited Windows process FFI crate `rcmake-winproc` (ADR-056), macOS SDK ACL checks with `calcifer-macos-acl` (ADR-057), and final probe-prelude splicing and cold write-tax cuts. Reached 27,953 of 27,953 (100.00 percent) three-OS `Tests/RunCMake`, 10 of 10 large C++ projects at strict L1 and L2, 100.00 percent observed CMake configure parity across all 64 of 64 `vcpkg` shards (1,520 of 1,520 scored ports out of 2,621 inspected, 0 mismatches, and 1,827 rcmake installs versus 1,812 for CMake), 40 of 40 benchmark cells faster than CMake 4.5.1 (1.03x to 13.15x, zero sub-1.0x cells anywhere), and 55.00 percent (44 of 80) on the sealed 240-repository unseen holdout.

## T3 Code, pstack, and 16 GB of memory

I ran the entire week inside T3 Code so one orchestrator thread could delegate across Antigravity, Claude Code, and Codex in isolated git worktrees instead of me copy-pasting between terminal tabs. All of this also happened right during the T3 Code telemetry drama, which honestly just made me realize Theo has so many goddamn haters. I knew people did not like him, but holy damn.

One workflow trick that quietly saved me on Loop E was forking a read-only side chat right next to the pure orchestrator. Whenever I wanted a quick status check, an ETA, CI shard logs, or live benchmark numbers, I asked the side chat instead of interrupting the orchestrator. It kept the main thread's context window clean, avoided messing up quiet-Mac benchmark runs, and gave me a clean way to send mid-flight steering (like killing the Sunday deadline) without knocking over running subagents.

For the general engineering and coding setup, I used Lauren Tan's pstack plugin, including skills like `poteto-mode`, `interrogate`, `show-me-your-work`, `deslop`, and `unslop`, alongside my own writing skill and model-routing sheet. Taken together with Theo's T3 Code, Antigravity, and free Grok from an X subscription renaming chat tabs, this might genuinely be the most chronically online on X dev stack ever assembled. You could probably predict my entire For You feed from my dotfiles alone. I capped Anthropic and OpenAI workers at high and xhigh and banned max, enforced `#![forbid(unsafe_code)]` across the workspace (with `licence_scan.py` locking down the single audited Windows FFI file in ADR-056), and put every OS call behind one `rcmake_host::Host` trait so half a million lines of generated Rust did not fall apart. I also asked it to search the web for developer wishlists and feature requests for CMake and implement them.

As for doing all of this on a 16 GB 13 inch M1 MacBook Pro, saying it was a struggle would be an understatement. Even with local Cargo capped at two slots (`CARGO_BUILD_JOBS=2` and `RUST_TEST_THREADS=3`) while read-only reviewers ran in parallel, the laptop lived deep in swap all week. At its peak, the Mac was using around 70 GB of memory in swap (yes, even I didn't know it was possible) with memory pressure in the yellow, and around 30 GB in swap was the average with memory pressure in yellow (occasionally red). Swap was not even the only hazard. On Day 6 at 20:18 UTC, `target/debug` (22 GiB), `/tmp/v022-*` benchmark trees, and an `xctrace` bundle filled the internal SSD down to 253 MiB free and crashed two orchestrator turns until cleanup freed 31 GiB, then dipped to 8.3 GiB again the next morning. Then at 00:24 UTC on Day 7, the local CMake 4.5.1 oracle silently hung forever inside `open()` because macOS popped up a Privacy and Security dialog asking if `CMake.app` could read `~/Documents` while nobody was looking at the screen. Still, this is just an example of how good Apple Silicon is. First gen Apple Silicon, six years old and still handling this much, hats off to you. If someone at Apple is somehow reading this, please still deliver my OLED MacBook early.

## Outcome-led engineering

I think the simplest way to describe this whole project is outcome-led engineering. My job was just setting the standards and raising the bar from version to version.

In v0.1.0, the standard was getting a complete safe-Rust engine running and pushing Linux RunCMake past 99 percent, even though real C++ projects were still at 0 of 10 strict L1 and the sealed unseen holdout was at 0 of 74. For v0.2.0 and v0.2.1, the bar moved to real-world compatibility, taking large projects to 10 of 10 at strict L2, `vcpkg` to 97.32 percent, and the locked holdout to 39.24 percent without letting any agent peek at the test manifest. By v0.2.2, the standard became 100.00 percent three-OS RunCMake, 10 of 10 large projects at strict L1 and L2, 100.00 percent `vcpkg` configure parity, 55.00 percent on the unseen holdout, and zero pending scorecard rows. I also refused to ship any benchmark cell slower than CMake, replying with a literal "come on man" when cold `duckdb` sat at 0.96x and `protobuf` sat at 0.86x, and forced a second full five-model review after the first round of fixes.

The other hard lesson was to stop putting agents on a clock. Early on I kept setting deadlines, including a hard 09:00 UTC Sunday cutoff for v0.2.2. They did not meet a single one of them, and every single time a deadline got close, the agents either rushed or ended the work prematurely just to beat the timer. At 02:35 UTC on Day 7, after checking progress in the side chat and seeing the code was almost done while the 64-shard `vcpkg` CI run made 09:00 UTC impossible, I told the side chat to relay one simple rule to the orchestrator. Remove the deadline, do not stop prematurely, and finish everything. Those extra six hours without a timer on the screen are what turned a rushed cut into the last 5 of 8,874 Windows RunCMake cases, both full five-model checks plus their fix waves, all 40 benchmark cells beating CMake, and 100.00 percent `vcpkg` configure parity. Give your agents time.

That is really it. Agents will happily write half a million lines of Rust in a week, and they will just as happily stop at 80 percent, leave a fake WASM fallback in your site, or spend $74 naming chat threads if you let them. I was just the grumpy motivational All Might telling it to go plus ultra, beyond its limits.

## TLDR

**The build.** Over seven days (151.2 wall-clock hours), 891 T3 Code threads produced 591 commits, 41 Rust crates, and 562,176 lines of Rust (all safe Rust except one audited 426-line Windows FFI file) on a 16 GB 13 inch M1 MacBook Pro that averaged around 30 GB of swap, peaked near 70 GB, and briefly hit 253 MiB of free disk space.

**The results.** The v0.2.2 release passes 27,953 of 27,953 three-OS `Tests/RunCMake` cases (100.00 percent), 10 of 10 large C++ projects at strict L1 and L2 parity, 100.00 percent observed CMake configure parity across all 64 of 64 `vcpkg` shards (1,520 of 1,520 scored ports out of 2,621 inspected, 1,827 rcmake installs versus 1,812 for CMake), 55.00 percent (44 of 80) on a sealed 240-repository unseen holdout, and 14,000,000 fuzz inputs with zero failures, while beating CMake 4.5.1 on all 40 tracked benchmark cells.

**The bill.** T3 Code tracked 24.6 billion processed tokens at an API-equivalent estimate of $8,718.12, saved $85,308.36 through prompt caching (97.6 percent cache reads), and ran on consumer subscriptions at roughly 12x to 15x API leverage.

**The dumbest line item.** Pointing T3 Code's thread renamer at Grok (`grok-4.7-build-fast`) burned $74.06 across 378 chat titles, costing more in total than Claude Sonnet 5.5 ($60.99) on 15 times fewer tokens. Grok didn't contribute anything to the build itself while Sonnet's wishlist searches shipped three native features.

**The loop that worked.** Same-family building and reviewing on ultrafast drove churn to 0.27 and cost $1,979.82 on Day 2. Switching to Gemini 4 Neon (xhigh) as a pure orchestrator with strict cross-family review cut churn to 0.09 (even when Sol rotated back in to build late waves under Opus review) and dropped Day 5 spend to $450.61 ($5.58 per 1,000 surviving lines of Rust).

**The big models.** Opus 5.5 and Neon designed better systems than Fable and Astra. GPT 6.2 Astra earned its keep vetoing broken invariants before code existed, and Claude Fable 5.2 earned its roughly $35-a-thread cost finding ugly real-world bugs right before tagging a release.

**The takeaway.** Running inside T3 Code with pstack, the whole project came down to outcome-led engineering, giving your model multiple personalities when the job changes (like telling Opus to act like a cynical, buzzkill skeptic instead of a builder), and giving agents enough time to finish. You can run the most chronically online on X stack imaginable and it still only gets you so far unless you set the standards, track where the numbers actually sit, stop putting rushed deadlines on the clock, and keep raising the bar from v0.1.0 through v0.2.2. Agents can do the impossible, you just have to keep motivating them and telling them to go beyond their limits.

![You too can rewrite anything in Rust](../assets/reflections/you-too-can-rewrite-anything-in-rust.png)
