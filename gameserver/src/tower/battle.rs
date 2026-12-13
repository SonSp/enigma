use crate::{error::AppError, player::battle::ActiveBattle};
use database::{
    db::game::{battle as battle_db, tower as tower_db},
    models::game::tower::TowerType,
};
use sonettobuf::{
    GetTowerInfoReply, TowerBattleFinishPush, TowerLayerUpdatePush, TowerMopUpReply,
    TowerResetSubEpisodeReply,
};
use sqlx::SqlitePool;
use std::collections::HashMap;

/// Everything a finished tower battle has to hand back to the client.
pub struct TowerBattleSettlement {
    pub finish_push: TowerBattleFinishPush,
    pub layer_update: Option<TowerLayerUpdatePush>,
    pub rewards: crate::logic::reward::AppliedRewards,
    pub material_changes: Vec<(u32, u32, i32)>,
}

pub async fn info(db: &SqlitePool, player_id: i64) -> Result<GetTowerInfoReply, AppError> {
    let (info, opens, towers, assist_bosses) = tower_db::get_tower_info(db, player_id).await?;
    Ok(GetTowerInfoReply {
        tower_opens: opens.into_iter().map(Into::into).collect(),
        towers,
        assist_bosses: assist_bosses.into_iter().map(Into::into).collect(),
        mop_up_times: Some(info.mop_up_times),
        trial_hero_season: Some(info.trial_hero_season),
    })
}

pub async fn mop_up(
    db: &SqlitePool,
    player_id: i64,
    times: i32,
) -> Result<
    (
        TowerMopUpReply,
        crate::logic::reward::AppliedRewards,
        Vec<(u32, u32, i32)>,
    ),
    AppError,
> {
    if times <= 0 {
        return Err(AppError::InvalidRequest);
    }
    let pass_layer = tower_db::tower_pass_layer(db, player_id, TowerType::Normal.id(), 0)
        .await?
        .ok_or(AppError::InvalidRequest)?;
    let reward =
        mop_up_reward(config::configs::get(), pass_layer).ok_or(AppError::InvalidRequest)?;
    let mut tx = db.begin().await?;
    let remaining = tower_db::consume_mop_up_times_in_transaction(&mut tx, player_id, times)
        .await?
        .ok_or(AppError::InvalidRequest)?;
    let mut rewards = crate::logic::reward::parse(reward);
    rewards.scale(times);
    let material_changes = rewards.material_changes();
    let applied = crate::logic::reward::RewardManager::new(player_id)
        .apply_in_transaction(&mut tx, db, rewards)
        .await?;
    tx.commit().await?;

    Ok((
        TowerMopUpReply {
            times: Some(times),
            mop_up_times: Some(remaining),
        },
        applied,
        material_changes,
    ))
}

pub(super) fn mop_up_reward(tables: &config::GameDB, pass_layer: i32) -> Option<&str> {
    tables
        .tower_mop_up
        .iter()
        .filter(|row| row.layer_num <= pass_layer)
        .max_by_key(|row| row.layer_num)
        .map(|row| row.reward.as_str())
}

pub async fn reset_sub_episode(
    db: &SqlitePool,
    player_id: i64,
    tower_type: i32,
    tower_id: i32,
    layer_id: i32,
    episode_id: i32,
) -> Result<TowerResetSubEpisodeReply, AppError> {
    let (layer_info, history_high_score) =
        tower_db::reset_sub_episode(db, player_id, tower_type, tower_id, layer_id, episode_id)
            .await?
            .ok_or(AppError::InvalidRequest)?;
    Ok(TowerResetSubEpisodeReply {
        tower_type: Some(tower_type),
        tower_id: Some(tower_id),
        layer_id: None,
        sub_episode: Some(episode_id),
        layer_info: Some(layer_info),
        history_high_score: Some(history_high_score),
        params: None,
    })
}

pub async fn abort_finish_push(
    db: &SqlitePool,
    player_id: i64,
    active: &ActiveBattle,
) -> Result<Option<TowerBattleFinishPush>, AppError> {
    let Some(tower_type) = active.tower_type else {
        return Ok(None);
    };
    let tower_id = active.tower_id.unwrap_or_default();
    let layer_id = active.layer_id.unwrap_or_default();
    let layer = tower_db::layer_info(db, player_id, tower_type, tower_id, layer_id).await?;
    let history_high_score =
        tower_db::tower_history_high_score(db, player_id, tower_type, tower_id)
            .await?
            .unwrap_or_default();

    Ok(Some(TowerBattleFinishPush {
        r#type: Some(tower_type),
        tower_id: Some(tower_id),
        layer_id: Some(layer_id),
        difficulty: Some(active.difficulty.unwrap_or_default()),
        score: Some(0),
        boss_level: Some(active.assist_boss_level.unwrap_or_default()),
        team_level: Some(active.team_level.unwrap_or_default()),
        layer,
        history_high_score: Some(history_high_score),
        params: None,
    }))
}

/// Settles a won tower battle: records the sub episode, unlocks the layer once every one of
/// its sub episodes is cleared, and pays the layer's first-clear reward the first time the
/// player pushes `pass_layer_id` past it.
pub async fn settle_victory(
    db: &SqlitePool,
    player_id: i64,
    active: &ActiveBattle,
) -> Result<TowerBattleSettlement, AppError> {
    let tower_type = active.tower_type.ok_or(AppError::InvalidRequest)?;
    let tower_id = active.tower_id.unwrap_or_default();
    let layer_id = active.layer_id.unwrap_or_default();
    let episode_id = active.episode_id;
    let difficulty = active.difficulty.unwrap_or_default();
    let assist_boss_id = active
        .fight_group
        .as_ref()
        .and_then(|group| group.assist_boss_id)
        .unwrap_or_default();
    let tables = config::configs::get();
    let heroes = resolve_heroes(db, player_id, active).await?;
    let teach = boss_teach_row(tables, tower_type, tower_id, layer_id, episode_id);

    let mut rewards = crate::logic::reward::AppliedRewards::default();
    let mut material_changes = Vec::new();
    let mut tx = db.begin().await?;

    if let Some(fight_id) = active.fight_id {
        battle_db::finish_fight_instance_in_transaction(&mut tx, player_id, fight_id).await?;
    }

    if let Some(teach) = teach {
        // Boss tutorial stage: record the clear, but it never advances a layer.
        if tower_db::insert_tower_pass_teach_in_transaction(
            &mut tx,
            player_id,
            tower_type,
            tower_id,
            teach.teach_id,
        )
        .await?
        {
            let reward = crate::logic::reward::parse(&teach.first_bonus);
            material_changes.extend(reward.material_changes());
            let applied = crate::logic::reward::RewardManager::new(player_id)
                .apply_in_transaction(&mut tx, db, reward)
                .await?;
            rewards.extend(applied);
        }
    } else {
        tower_db::ensure_tower_in_transaction(&mut tx, player_id, tower_type, tower_id).await?;
        tower_db::upsert_tower_layer_in_transaction(
            &mut tx, player_id, tower_type, tower_id, layer_id, 0,
        )
        .await?;
        tower_db::upsert_tower_episode_in_transaction(
            &mut tx,
            player_id,
            tower_type,
            tower_id,
            layer_id,
            episode_id,
            1,
            assist_boss_id,
        )
        .await?;
        tower_db::replace_tower_episode_heroes_in_transaction(
            &mut tx,
            player_id,
            tower_type,
            tower_id,
            layer_id,
            episode_id,
            &heroes,
        )
        .await?;

        let passed = tower_db::tower_layer_passed_episodes_in_transaction(
            &mut tx, player_id, tower_type, tower_id, layer_id,
        )
        .await?;
        let expected = layer_sub_episodes(tables, tower_type, tower_id, layer_id, difficulty);
        let layer_cleared =
            !expected.is_empty() && expected.iter().all(|episode| passed.contains(episode));

        if layer_cleared {
            let previous = tower_db::advance_tower_pass_layer_in_transaction(
                &mut tx, player_id, tower_type, tower_id, layer_id, 0,
            )
            .await?;
            // Only the first clear of a layer pays out.
            if layer_id > previous
                && let Some(raw) = layer_first_clear_reward(tables, tower_type, tower_id, layer_id)
            {
                let reward = crate::logic::reward::parse(&raw);
                material_changes.extend(reward.material_changes());
                let applied = crate::logic::reward::RewardManager::new(player_id)
                    .apply_in_transaction(&mut tx, db, reward)
                    .await?;
                rewards.extend(applied);
            }
        }
    }

    tx.commit().await?;

    let layer = tower_db::layer_info(db, player_id, tower_type, tower_id, layer_id).await?;
    let history_high_score =
        tower_db::tower_history_high_score(db, player_id, tower_type, tower_id)
            .await?
            .unwrap_or_default();
    let layer_update = layer.as_ref().map(|layer| TowerLayerUpdatePush {
        r#type: Some(tower_type),
        tower_id: Some(tower_id),
        layers: vec![layer.clone()],
    });

    Ok(TowerBattleSettlement {
        finish_push: TowerBattleFinishPush {
            r#type: Some(tower_type),
            tower_id: Some(tower_id),
            layer_id: Some(layer_id),
            difficulty: Some(difficulty),
            score: Some(0),
            boss_level: Some(active.assist_boss_level.unwrap_or_default()),
            team_level: Some(active.team_level.unwrap_or_default()),
            layer,
            history_high_score: Some(history_high_score),
            params: None,
        },
        layer_update,
        rewards,
        material_changes,
    })
}

/// Reports a lost tower battle without touching any progress.
pub async fn settle_failed(
    db: &SqlitePool,
    player_id: i64,
    active: &ActiveBattle,
) -> Result<TowerBattleFinishPush, AppError> {
    abort_finish_push(db, player_id, active)
        .await?
        .ok_or(AppError::InvalidRequest)
}

/// Every sub episode that has to be cleared before `layer_id` counts as passed.
pub(super) fn layer_sub_episodes(
    tables: &config::GameDB,
    tower_type: i32,
    tower_id: i32,
    layer_id: i32,
    difficulty: i32,
) -> Vec<i32> {
    if tower_type == TowerType::Normal.id() {
        tables
            .tower_permanent_episode
            .iter()
            .filter(|row| row.layer_id == layer_id)
            .flat_map(|row| row.episode_ids.split('|'))
            .filter_map(|id| id.parse::<i32>().ok())
            .collect()
    } else if tower_type == TowerType::Boss.id() {
        tables
            .tower_boss_episode
            .iter()
            .filter(|row| row.tower_id == tower_id && row.layer_id == layer_id)
            .map(|row| row.episode_id)
            .collect()
    } else {
        tables
            .tower_limited_episode
            .iter()
            .filter(|row| {
                row.season == tower_id && row.layer_id == layer_id && row.difficulty == difficulty
            })
            .map(|row| row.episode_id)
            .collect()
    }
}

/// First-clear reward of `layer_id`, with the layer's extra SP reward folded in.
pub(super) fn layer_first_clear_reward(
    tables: &config::GameDB,
    tower_type: i32,
    tower_id: i32,
    layer_id: i32,
) -> Option<String> {
    if tower_type == TowerType::Normal.id() {
        let row = tables
            .tower_permanent_episode
            .iter()
            .find(|row| row.layer_id == layer_id)?;
        let mut raw = row.first_reward.clone();
        if !row.sp_reward.trim().is_empty() {
            if !raw.is_empty() {
                raw.push('|');
            }
            raw.push_str(&row.sp_reward);
        }
        Some(raw)
    } else if tower_type == TowerType::Boss.id() {
        tables
            .tower_boss_episode
            .iter()
            .find(|row| row.tower_id == tower_id && row.layer_id == layer_id)
            .map(|row| row.first_reward.clone())
    } else {
        None
    }
}

pub(super) fn boss_teach_row(
    tables: &config::GameDB,
    tower_type: i32,
    tower_id: i32,
    layer_id: i32,
    episode_id: i32,
) -> Option<&config::tower_boss_teach::TowerBossTeach> {
    // Tutorial stages are the only boss battles reported with `layer_id == 0`.
    if tower_type != TowerType::Boss.id() || layer_id != 0 {
        return None;
    }
    tables
        .tower_boss_teach
        .iter()
        .find(|row| row.tower_id == tower_id && row.episode_id == episode_id)
}

/// Maps the battle's hero uids to `(hero_id, trial_id, equip_uids)`, dropping empty slots
/// and trial heroes (negative uids) so only the player's own roster is locked in.
async fn resolve_heroes(
    db: &SqlitePool,
    player_id: i64,
    active: &ActiveBattle,
) -> Result<Vec<(i32, i32, Vec<i64>)>, AppError> {
    let Some(group) = active.fight_group.as_ref() else {
        return Ok(Vec::new());
    };
    let uids = group
        .hero_list
        .iter()
        .chain(group.sub_hero_list.iter())
        .filter(|uid| **uid > 0)
        .copied()
        .collect::<Vec<_>>();
    if uids.is_empty() {
        return Ok(Vec::new());
    }

    let owned = sqlx::query_as::<_, (i64, i32)>("SELECT uid, hero_id FROM heroes WHERE user_id = ?")
        .bind(player_id)
        .fetch_all(db)
        .await?
        .into_iter()
        .collect::<HashMap<_, _>>();
    let equips = group
        .equips
        .iter()
        .filter_map(|equip| equip.hero_uid.map(|uid| (uid, equip.equip_uid.clone())))
        .collect::<HashMap<_, _>>();

    Ok(uids
        .into_iter()
        .filter_map(|uid| {
            owned.get(&uid).map(|hero_id| {
                (
                    *hero_id,
                    0,
                    equips.get(&uid).cloned().unwrap_or_default(),
                )
            })
        })
        .collect())
}
