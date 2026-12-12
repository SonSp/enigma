# Fork changes

This fork carries a small, self-contained patch set on top of
[upstream enigma](https://github.com/yoncodes/enigma). Everything here is either a
local gameplay fix or build/deploy knowledge that came out of running it. Upstream has
**not** been asked about these patches yet.

| # | Patch | Area | Base commit |
|---|---|---|---|
| 1 | Room synthesis consumed materials but never granted the product | `database`, `logic`, `gameserver` | `153b62bd` |

---

## 1. Room synthesis consumed materials but never granted the product

**Symptom.** In the wilderness "Wishing Spring" (如愿甘泉) station, using
*DOOR OF CREATION* behaved like this: ingredient counts went **down**, the crafting
animation played, and the finished product count stayed exactly the same. Every recipe
was affected — 洞悉 / 荒原 / 共鸣 / 心相 alike. Stamina-free, no error toast, nothing
recoverable afterwards.

**Root cause.** Crafting and the idle production lines (微尘钟楼 / 利齿市集) share one
command, `StartProductionLineCmd`, and the server treated both as the same timer-driven
queue:

1. `logic::room::production::start_production_line` ran `reward::consume` over
   `formula.cost_material` + `formula.cost_score` and then called
   `room_ob::start_production_line_in_transaction`. It never read `formula.produce`
   and never called `reward::apply_in_transaction`.
2. `room_ob::production_timing()` returns `None` for any line/formula pair that is not
   `logic == PRODUCT_LINE_LOGIC` or does not have a positive `cost_reserve` / `cost_time`.
   All crafting recipes have `costTime = 0` (41 of the 53 recipes), and the Wishing
   Spring line itself has `logic = 2`. So the timing lookup was always `None`.
3. On `None`, `start_production_line_in_transaction` filled
   `user_room_production_lines.finish_count` with the requested count via
   `.unwrap_or((requested_count, 0))` — **overwriting**, not accumulating — and set the
   line up as if it were waiting on a timer.
4. Granting only ever happened in `gain_production_line`, which runs from
   `GainProductionLineCmd`. The crafting UI has no collect action, so that command is
   never sent for this station: the row sat there with a stale `finish_count` forever and
   the product was never applied.

**Fix.**

| File | Change |
|---|---|
| `database/src/db/game/room_ob.rs` | `production_timing() == None` now resets `finish_count` **and** `next_finish_time` to `0` instead of storing the requested count, so an instant craft leaves no phantom queue behind. Added `production_line_is_timed()` as the single public way to ask that question. |
| `logic/src/room/mod.rs` | `ProductionStart` gained `rewards`, `reward_material_changes` and `total_count`. |
| `logic/src/room/production.rs` | `start_production_line` takes `formula_produces: &[(formula_id, count)]`. An empty list still means "start this line as configured" and falls back to `init_formula`. Timed lines keep the original code path verbatim (`start_timed_production_line`). Instant lines go through `synthesize_production_steps`, which walks the steps **inside one transaction**: consume → apply → next step, so a one-click multi-tier chain can spend the intermediate produced by the step before it. Crafted output is intentionally **not** passed through `scale_production_rewards` — the room vigor bonus belongs to the timed queue only. |
| `gameserver/src/handlers/room/production.rs` | Forwards the whole `formula_produce` list instead of only `.first()`, pushes the granted items with `MaterialGetApproach::RoomProductChange`, and reports `total_count` to the room task event. |
| `logic/src/room/tests.rs` | Single-step craft, multi-step chain (step 1 output spent by step 2), whole-chain rollback when a later step is unaffordable, and a timed-line regression test asserting the queue still waits and grants nothing early. |

**Behaviour after the patch.** Ingredient and currency go down by the recipe cost, the
product goes up by exactly `produce × count` with no vigor scaling, the line record is
left at `finish_count = 0`, and the client receives a normal "material gained" push.
Timed lines are untouched.

**Verification.** `cargo test -p logic` (341 passing) and `cargo test -p gameserver`
(120 passing). Confirmed in game on a live server: normal and multi-tier crafting both
credit the backpack.

---

## Build & deploy notes

These are consequences of how the server is structured, worth knowing before you rebuild
anything:

- **Ship all three binaries from the same commit.** `sqlx` migrations are embedded in
  every binary (`gameserver`, `sdkserver`, `muipserver`) from the shared `database`
  crate. If one of them is older than the others, the two builds disagree about the
  migration checksums stored in `_sqlx_migrations`. Each process then tries to
  "rescue" the shared SQLite file in turn — dump all rows, rebuild the schema, restore
  rows, rename over the original — and while one holds the file open the other fails the
  final promote with `Access denied`. The visible result is a rescue loop plus errors
  such as `no such table: …` from the older schema. Rebuilding all three together makes
  it a single, clean, one-time schema upgrade.

- **The rescue needs exclusive access to the database file.** It finishes with an atomic
  rename over the live file, so no other server process may have it open. When the
  migration set changes, start one service alone, let it log `DB rescue complete`, and
  only then start the others.

- **`data/excel2json` must sit at the workspace root for tests.** The game-data tables
  are git-ignored; CI clones
  [sonetto-data](https://gitlab.com/yoncodes/sonetto-data) into `data/excel2json` before
  building. `logic` and `config` unit tests read that path and panic without it.

- **Debug-build stack size.** `cargo test -p gameserver` can hit
  `STATUS_STACK_OVERFLOW` in
  `net::router::tests::weekwalk::weekwalk_info_routes_into_a_valid_prebattle_selection`.
  That is pre-existing and unrelated to this fork's patch; raise the thread stack, e.g.
  `RUST_MIN_STACK=33554432`, and the whole suite passes.

- **Only `cargo build --release` copies `common/Config.toml` beside the binaries**
  (`common/build.rs` is a no-op outside the release profile).
