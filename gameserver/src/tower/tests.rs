use super::*;
use crate::player::battle::ActiveBattle;
use database::db::game::tower as tower_db;
use database::models::game::heros::UserHeroModel;
use database::models::game::tower::TowerType;
use sonettobuf::{FightEquip, FightGroup};
use sqlx::sqlite::SqlitePoolOptions;
use sqlx::SqlitePool;

async fn tower_pool(user_id: i64, username: &str) -> SqlitePool {
    let data_dir = format!("{}/../data/excel2json", env!("CARGO_MANIFEST_DIR"));
    let _ = config::init(&data_dir);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    database::run_migrations(&pool).await.unwrap();
    sqlx::query("INSERT INTO users (id, username, created_at, updated_at) VALUES (?, ?, 0, 0)")
        .bind(user_id)
        .bind(username)
        .execute(&pool)
        .await
        .unwrap();
    database::db::starter_data::load_all_starter_data(&pool, user_id)
        .await
        .unwrap();
    pool
}

fn fight_group(hero_uid: i64, equip_uid: i64) -> FightGroup {
    FightGroup {
        hero_list: vec![hero_uid],
        equips: vec![FightEquip {
            hero_uid: Some(hero_uid),
            equip_uid: vec![equip_uid],
            equip_id: vec![0],
        }],
        ..Default::default()
    }
}

fn normal_layer(episode_id: i32, layer_id: i32, group: FightGroup) -> ActiveBattle {
    ActiveBattle {
        tower_type: Some(TowerType::Normal.id()),
        tower_id: Some(0),
        layer_id: Some(layer_id),
        episode_id,
        difficulty: Some(0),
        fight_group: Some(group),
        ..Default::default()
    }
}

async fn item_quantity(pool: &SqlitePool, user_id: i64, item_id: i32) -> i32 {
    sqlx::query_scalar("SELECT quantity FROM items WHERE user_id = ? AND item_id = ?")
        .bind(user_id)
        .bind(item_id)
        .fetch_optional(pool)
        .await
        .unwrap()
        .unwrap_or(0)
}

async fn currency_quantity(pool: &SqlitePool, user_id: i64, currency_id: i32) -> i32 {
    sqlx::query_scalar("SELECT quantity FROM currencies WHERE user_id = ? AND currency_id = ?")
        .bind(user_id)
        .bind(currency_id)
        .fetch_optional(pool)
        .await
        .unwrap()
        .unwrap_or(0)
}

#[tokio::test]
async fn normal_layer_single_stage_pays_its_first_reward_once() {
    let pool = tower_pool(41, "tower-clear").await;
    let hero_uid = UserHeroModel::new(41, pool.clone())
        .create_hero(3023)
        .await
        .unwrap();
    let active = normal_layer(90000101, 1, fight_group(hero_uid, 90001));

    let settlement = settle_victory(&pool, 41, &active).await.unwrap();

    let (curr, history): (i32, i32) = sqlx::query_as(
        "SELECT curr_high_score, history_high_score FROM user_tower_layers
         WHERE user_id = 41 AND tower_type = 1 AND tower_id = 0 AND layer_id = 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((curr, history), (0, 0));
    let (status, assist_boss_id): (i32, i32) = sqlx::query_as(
        "SELECT status, assist_boss_id FROM user_tower_episodes
         WHERE user_id = 41 AND tower_type = 1 AND tower_id = 0 AND layer_id = 1
           AND episode_id = 90000101",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((status, assist_boss_id), (1, 0));
    assert_eq!(
        tower_db::tower_pass_layer(&pool, 41, 1, 0).await.unwrap(),
        Some(1)
    );

    // firstReward = 1#620102#15|1#620101#200|1#110103#2
    assert_eq!(item_quantity(&pool, 41, 620_102).await, 15);
    assert_eq!(item_quantity(&pool, 41, 620_101).await, 200);
    assert_eq!(item_quantity(&pool, 41, 110_103).await, 2);

    // The roster is locked in for later sub episodes / reset handling.
    let heroes: Vec<(i32, i32)> = sqlx::query_as(
        "SELECT hero_id, trial_id FROM user_tower_episode_heroes
         WHERE user_id = 41 AND episode_id = 90000101",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(heroes, vec![(3023, 0)]);
    let equips: Vec<i64> = sqlx::query_scalar(
        "SELECT equip_uid FROM user_tower_episode_hero_equips
         WHERE user_id = 41 AND episode_id = 90000101 AND hero_id = 3023",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(equips, vec![90001]);

    let layer = settlement.finish_push.layer.as_ref().unwrap();
    assert_eq!(layer.layer_id, Some(1));
    assert_eq!(layer.episode_n_os.len(), 1);
    assert_eq!(layer.episode_n_os[0].episode_id, Some(90000101));
    assert_eq!(layer.episode_n_os[0].status, Some(1));
    assert_eq!(settlement.layer_update.as_ref().unwrap().layers.len(), 1);
    assert!(!settlement.material_changes.is_empty());
}

#[tokio::test]
async fn normal_layer_replay_does_not_pay_the_first_reward_again() {
    let pool = tower_pool(42, "tower-replay").await;
    let hero_uid = UserHeroModel::new(42, pool.clone())
        .create_hero(3023)
        .await
        .unwrap();
    let active = normal_layer(90000101, 1, fight_group(hero_uid, 90001));

    settle_victory(&pool, 42, &active).await.unwrap();
    let replay = settle_victory(&pool, 42, &active).await.unwrap();

    assert_eq!(
        tower_db::tower_pass_layer(&pool, 42, 1, 0).await.unwrap(),
        Some(1)
    );
    assert_eq!(item_quantity(&pool, 42, 110_103).await, 2);
    assert_eq!(item_quantity(&pool, 42, 620_101).await, 200);
    assert!(replay.material_changes.is_empty());
    assert!(replay.rewards.item_ids.is_empty());
    assert_eq!(
        replay.finish_push.layer.unwrap().episode_n_os.len(),
        1,
        "a replay still reports the cleared sub episode"
    );
}

#[tokio::test]
async fn elite_layer_unlocks_only_after_every_sub_stage_is_cleared() {
    let pool = tower_pool(43, "tower-elite").await;
    let hero_uid = UserHeroModel::new(43, pool.clone())
        .create_hero(3023)
        .await
        .unwrap();
    // Layer 25 has two sub stages: 90002501 / 90002502.
    let first = normal_layer(90002501, 25, fight_group(hero_uid, 90002));
    let first_settlement = settle_victory(&pool, 43, &first).await.unwrap();

    assert_eq!(
        tower_db::tower_pass_layer(&pool, 43, 1, 0).await.unwrap(),
        Some(0),
        "one cleared sub stage must not unlock the layer"
    );
    assert!(first_settlement.material_changes.is_empty());
    assert_eq!(item_quantity(&pool, 43, 110_304).await, 0);
    let status: i32 = sqlx::query_scalar(
        "SELECT status FROM user_tower_episodes
         WHERE user_id = 43 AND layer_id = 25 AND episode_id = 90002501",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status, 1);

    let second = normal_layer(90002502, 25, fight_group(hero_uid, 90002));
    let second_settlement = settle_victory(&pool, 43, &second).await.unwrap();

    assert_eq!(
        tower_db::tower_pass_layer(&pool, 43, 1, 0).await.unwrap(),
        Some(25)
    );
    // firstReward 2#2#120 + spReward 2#2#120 -> 240 currency, plus 1#110304#1
    assert_eq!(currency_quantity(&pool, 43, 2).await, 240);
    assert_eq!(item_quantity(&pool, 43, 110_304).await, 1);
    assert_eq!(
        second_settlement
            .finish_push
            .layer
            .unwrap()
            .episode_n_os
            .len(),
        2
    );
}

#[tokio::test]
async fn lost_tower_battle_reports_without_writing_progress() {
    let pool = tower_pool(44, "tower-fail").await;
    let active = normal_layer(90000101, 1, FightGroup::default());

    let finish = settle_failed(&pool, 44, &active).await.unwrap();

    assert_eq!(finish.r#type, Some(1));
    assert_eq!(finish.layer_id, Some(1));
    assert_eq!(finish.score, Some(0));
    assert!(finish.layer.is_none());
    assert_eq!(
        tower_db::tower_pass_layer(&pool, 44, 1, 0).await.unwrap(),
        Some(0)
    );
    for table in [
        "user_tower_layers",
        "user_tower_episodes",
        "user_tower_episode_heroes",
        "user_tower_episode_hero_equips",
    ] {
        let rows: i64 = sqlx::query_scalar(&format!(
            "SELECT COUNT(*) FROM {table} WHERE user_id = 44"
        ))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(rows, 0, "{table} must stay empty");
    }
}

#[test]
fn mop_up_uses_the_highest_unlocked_reward_tier() {
    let data_dir = format!("{}/../data/excel2json", env!("CARGO_MANIFEST_DIR"));
    let _ = config::init(&data_dir);
    assert_eq!(
        battle::mop_up_reward(config::configs::get(), 49),
        Some("1#620102#5|1#620101#75")
    );
}

#[tokio::test]
async fn custom_talent_plan_uses_config_costs_and_persists_the_selection() {
    let data_dir = format!("{}/../data/excel2json", env!("CARGO_MANIFEST_DIR"));
    let _ = config::init(&data_dir);
    let tables = config::configs::get();
    let root = tables
        .tower_assist_talent
        .iter()
        .find(|row| row.start_node == 1)
        .unwrap();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    database::run_migrations(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO users (id, username, created_at, updated_at) VALUES (16, 'talent', 0, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    database::db::starter_data::load_all_starter_data(&pool, 16)
        .await
        .unwrap();

    change_talent_plan(&pool, 16, root.boss_id, 1)
        .await
        .unwrap();
    let before = tower_db::active_talent_plan(&pool, 16, root.boss_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !tower_db::activate_talent(
            &pool,
            16,
            root.boss_id,
            before.plan_id,
            root.node_id,
            before.talent_point + 1,
            before.talent_point - root.consume,
        )
        .await
        .unwrap()
    );
    let remaining = activate_talent(&pool, 16, root.boss_id, root.node_id)
        .await
        .unwrap();
    assert_eq!(remaining, before.talent_point - root.consume);
    let restored = reset_talent(&pool, 16, root.boss_id, root.node_id)
        .await
        .unwrap();
    assert_eq!(restored, before.talent_point);
}

#[tokio::test]
async fn fresh_state_comes_from_config_without_live_account_progress() {
    let data_dir = format!("{}/../data/excel2json", env!("CARGO_MANIFEST_DIR"));
    let _ = config::init(&data_dir);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    database::run_migrations(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO users (id, username, created_at, updated_at) VALUES (15, 'tower', 0, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    database::db::starter_data::load_all_starter_data(&pool, 15)
        .await
        .unwrap();

    let reply = info(&pool, 15).await.unwrap();
    assert_eq!(reply.mop_up_times, Some(8));
    assert!(reply.towers.iter().all(|tower| {
        tower.pass_layer_id == Some(0)
            && tower.history_high_score == Some(0)
            && tower.layer_n_os.is_empty()
    }));
    assert!(reply.assist_bosses.iter().all(|boss| {
        boss.level == Some(1)
            && boss.talent_plans.len() == 4
            && boss.use_talent_plan.unwrap_or_default() > 4
    }));
    assert_eq!(
        sqlx::query_scalar::<_, i32>("SELECT COUNT(*) FROM user_tower_opens")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    assert!(!reply.tower_opens.is_empty());
}

#[tokio::test]
async fn abort_finish_reports_the_saved_layer_and_battle_levels() {
    let data_dir = format!("{}/../data/excel2json", env!("CARGO_MANIFEST_DIR"));
    let _ = config::init(&data_dir);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    database::run_migrations(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO users (id, username, created_at, updated_at) VALUES (17, 'finish', 0, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    database::db::starter_data::load_all_starter_data(&pool, 17)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO user_tower_layers
         (user_id, tower_type, tower_id, layer_id) VALUES (17, 1, 0, 25)",
    )
    .execute(&pool)
    .await
    .unwrap();

    let push = abort_finish_push(
        &pool,
        17,
        &ActiveBattle {
            tower_type: Some(1),
            tower_id: Some(0),
            layer_id: Some(25),
            difficulty: Some(0),
            team_level: Some(180),
            assist_boss_level: Some(10),
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .unwrap();

    assert_eq!(push.score, Some(0));
    assert_eq!(push.boss_level, Some(10));
    assert_eq!(push.team_level, Some(180));
    assert_eq!(push.layer.unwrap().layer_id, Some(25));
}
