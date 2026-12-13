# Fork changes

This fork carries a small, self-contained patch set on top of
[upstream enigma](https://github.com/yoncodes/enigma). Everything here is either a
local gameplay fix or build/deploy knowledge that came out of running it. Upstream has
**not** been asked about these patches yet.

| # | Patch | Area | Base commit |
|---|---|---|---|
| 1 | Room synthesis consumed materials but never granted the product | `database`, `logic`, `gameserver` | `153b62bd` |
| 2 | Story clears never cleared the fairytale difficulty of the same stage | `config`, `gameserver` | `6d79875d` |
| 3 | Tower (Mist Sea) battles never settled: no progress, no reward, no push | `database`, `gameserver` | `ed8cb587` |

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
(120 passing at the time; 121 after patch 2). Confirmed in game on a live server: normal
and multi-tier crafting both credit the backpack.

---

## 2. Story clears never cleared the fairytale difficulty of the same stage

**Symptom.** From the 4th story chapter onwards every stage is offered in three
difficulties, and the leftmost one (the fairytale / drama mode) never lit up. Clearing a
stage on story difficulty left its fairytale stars dark until the next login, and often
permanently. The MUIP "clear the whole chapter" action had the same gap: it filled in the
story and hard difficulties but left the fairytale chapters untouched.

**Root cause.** Two independent halves:

1. *Settlement only knew about the episode that was played.*
   `settle_completion_in_transaction` wrote progress for `episode_id` (e.g. `10403`) and
   pushed one `DungeonUpdatePush`. The fairytale variant of the same stage is a separate
   episode in a separate chapter (`403` in chapter `4`), linked back through
   `Episode::chain_episode` — which nothing ever read. Since the client only ever asks the
   server about the episode ids it already knows, the fairytale row stayed at star 0 and no
   push told the map to redraw it.
2. *The chapter family logic ignored the fairytale chapters.*
   `ChapterKind::is_story_family` accepted only `Story (1)` and `Hard (2)`, so `type = 28`
   chapters (added from the 4th chapter onwards) were treated as standalone: neither
   `chapter_family_ids(104)` nor `episode_family_ids(10403)` reached them, and a GM unlock
   took the two-member family at face value. Matching on `name` could not fix it either,
   because fairytale episodes are **unnamed** and would have matched their whole chapter.

**Fix.**

| File | Change |
|---|---|
| `config/src/dungeon.rs` | Added `ChapterKind::Drama = 28` and accepted it in `is_story_family`, so a story chapter's family is `[4, 104, 204]`. Reworked `episode_family_ids` to resolve an unnamed episode through `chain_episode` first (new `named_counterpart` helper), then match names, then pull `chain_episode` from every member, so all three of `403 / 10403 / 20401` report the same family. Family ids are now sorted, which also makes `chapter_family_ids` deterministic. |
| `gameserver/src/dungeon/settlement.rs` | `DungeonSettlement` gained `extra_dungeon_updates`. Inside the same transaction the settlement now also writes the `chain_episode` episode's progress (same star) and pushes it; on the fairytale episode's first clear it additionally settles that episode's rewards, because the client never visits that episode and so would never earn them. |
| `gameserver/src/handlers/dungeon.rs` | Pushes `extra_dungeon_updates` between the main `DungeonUpdatePushCmd` and `DungeonEndDungeonPushCmd`, so the fairytale stars light up without a relog. |

**Why the reward rides along.** Fairytale episodes carry a first-clear bonus (`firstBonus`,
e.g. Clear Drop x20 + 3 materials) but zero repeat and zero advanced bonus. The bonus is
granted on `first_pass = (previous_star == 0)`, so writing the progress row alone would
have consumed that first pass silently and the reward could never be earned again.
Settling it together costs nothing extra on replays: a second clear sees
`previous_star > 0` and grants nothing.

**Verification.** `cargo test -p config` (12 passing), `cargo test -p logic dungeon`
(15 passing), `cargo test -p logic` (341 passing),
`RUST_MIN_STACK=33554432 cargo test -p gameserver` (121 passing). New tests cover the
family mapping for both directions and a full settlement that must write both episodes,
push the fairytale update, pay its first-clear bonus exactly once.

---

## 3. Tower (Mist Sea) battles never settled

**Symptom.** Finishing a Mist Sea tower battle left the client stuck on a blank settlement
screen. Winning granted nothing at all: no star, no progress, no reward.

**Root cause.** `on_fight_end_fight` excluded tower battles from dungeon settlement:

```rust
} else if !is_abort && won
    && (compose_handled || (active.tower_type.is_none() && active.act229_context.is_none()))
```

A winning tower battle matches neither that branch nor the earlier ones, so it fell through
to the catch-all `else if let Some(fight_id) = active.fight_id { finish_fight_instance(…) }`
— which only closes the fight instance. Nothing wrote `user_tower_episodes` /
`user_tower_layers` / `user_towers.pass_layer_id`, no first-clear reward was paid, and
neither `TowerBattleFinishPushCmd` nor `TowerLayerUpdatePushCmd` was ever sent. Losses and
aborts had the same missing push, and `on_dungeon_end_dungeon` had no tower branch either.

On the database side the three helpers that looked like they did this job
(`update_tower_layer_score`, `update_tower_episode_status`, `update_tower_pass_layer`) were
dead code, and the first two were bare `UPDATE`s that affect zero rows for a layer the
player has never cleared.

**Fix.**

| File | Change |
|---|---|
| `database/src/db/game/tower.rs` | Replaced the dead `UPDATE` helpers with transaction-scoped ones: `ensure_tower_in_transaction`, `upsert_tower_layer_in_transaction` (upsert with `MAX(history_high_score)`), `upsert_tower_episode_in_transaction`, `replace_tower_episode_heroes_in_transaction` (rewrites the locked roster and its psychubes), `tower_layer_passed_episodes_in_transaction`, `advance_tower_pass_layer_in_transaction` (returns the *previous* `pass_layer_id` so callers can tell a first clear from a replay), `insert_tower_pass_teach_in_transaction`. Everything takes `&mut **tx`: the test pool has a single connection, so a helper must never touch `&SqlitePool` while the transaction is open. |
| `gameserver/src/tower/battle.rs` | Added `TowerBattleSettlement` plus `settle_victory` — inside one transaction it closes the fight instance, records the sub episode (with `assist_boss_id` and the roster), unlocks the layer once every sub episode is cleared, advances `pass_layer_id`, and pays the layer's first-clear reward only the first time. Boss tutorial stages (`layer_id == 0`) instead just record the teach and pay its one-off bonus. `settle_failed` reuses `abort_finish_push` and touches no progress. Config helpers cover the three tower kinds: `Normal` sub episodes come from `tower_permanent_episode.episode_ids`, `Boss` from `tower_boss_episode`, `Limited` from the `(season, layer_id, difficulty)` row; `Normal` layers also fold the elite-only `spReward` into the first-clear payout. |
| `gameserver/src/handlers/dungeon.rs` | Added `send_tower_settlement` (reward pushes → `TowerLayerUpdatePushCmd` → `TowerBattleFinishPushCmd`) and a `!compose_handled && tower_type.is_some()` branch in both `on_fight_end_fight` and `on_dungeon_end_dungeon`. Pushes go out after `clear_active()` and before the end-fight push, so the settlement screen has data by the time the client asks for it. |

**Deliberate choices.** Tutorial stages are gated on `layer_id == 0` in addition to
`tower_type == Boss` so they cannot collide with a real boss layer of the same tower. Layer
score is currently written as `0` — `MAX()` keeps that from ever lowering an existing
score, and wiring real scoring in later only means passing the battle's score through.

**Verification.** `cargo test -p database` (58 passing),
`RUST_MIN_STACK=33554432 cargo test -p gameserver tower` (10 passing),
`RUST_MIN_STACK=33554432 cargo test -p gameserver` (125 passing). New tests cover a
single-stage first clear, a replay that must not pay twice, an elite layer that only unlocks
after both sub stages are cleared, and a loss that reports without writing any progress.

---

## Local data patches

The `.gitignore` keeps `/data/` out of the repo, so these are **not** part of any commit.
Re-apply them whenever the game data is re-downloaded or upgraded.

- **Insight resource stages drop 2 on stages 2 / 4 / 6.** `data/excel2json/episode.json`,
  chapters `701`–`704` (chapter type `7`, the four afflatus breakthrough stages), stages
  `2`, `4` and `6`: `rewardList` and `rewardDisplayList` changed from `#1` to `#2`. Stages
  `1 / 3 / 5` stay at `#1`. The stock data has every stage at `#1` while the sibling resource
  chapters (experience, sharpodonty) do scale per stage, so this looks like a data gap rather
  than a server bug — the server grants exactly what `rewardList` says.
  No rebuild needed (the tables load at startup), just a restart.

`logic/src/dungeon/tests.rs` deliberately reads the drop count back from
`episode.reward_list` instead of hard-coding it, so the test suite passes both with the stock
data and with this local patch applied.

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
