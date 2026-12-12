use super::hero::current_room_building_degree;
use super::*;

impl RoomManager {
    pub async fn production_line_info(
        &self,
        db: &SqlitePool,
        ids: &[i32],
    ) -> Result<ProductionLineInfoReply, AppError> {
        Ok(ProductionLineInfoReply {
            production_lines: room_ob::get_production_lines(db, self.player_id, ids)
                .await?
                .into_iter()
                .map(Into::into)
                .collect(),
        })
    }

    /// Starts a production line.
    ///
    /// `formula_produces` carries one `(formula_id, count)` step per crafted formula: the
    /// client sends the whole chain when it one-click crafts several tiers. An empty slice
    /// means "start this line as configured" and falls back to its `init_formula`.
    ///
    /// Timed lines (微尘钟楼 / 利齿市集) keep their old behaviour: consume now, the client
    /// collects from the queue with `GainProductionLineCmd`. Instant lines (如愿甘泉
    /// synthesis) never get collected, so every step's products are granted right here.
    pub async fn start_production_line(
        &self,
        db: &SqlitePool,
        tables: &config::GameDB,
        line_id: i32,
        formula_produces: &[(i32, i32)],
    ) -> Result<ProductionStart, AppError> {
        let mut steps: Vec<(i32, i32)> = formula_produces
            .iter()
            .map(|&(formula_id, count)| (formula_id, count.max(1)))
            .collect();
        if steps.is_empty() {
            let init_formula = tables
                .production_line
                .get(line_id)
                .map(|line| line.init_formula)
                .ok_or(AppError::InvalidRequest)?;
            steps.push((init_formula, 1));
        }
        let total_count = steps.iter().map(|&(_, count)| count).sum::<i32>();
        let (first_formula_id, first_count) = steps[0];

        // Read outside any transaction: a single-connection pool would deadlock otherwise.
        let level = room_ob::get_production_lines(db, self.player_id, &[line_id])
            .await?
            .into_iter()
            .find(|line| line.line_id == line_id)
            .map(|line| line.level)
            .ok_or(AppError::InvalidRequest)?;

        if room_ob::production_line_is_timed(line_id, first_formula_id, level) {
            return self
                .start_timed_production_line(db, tables, line_id, first_formula_id, first_count, total_count)
                .await;
        }

        self.synthesize_production_steps(db, tables, line_id, &steps, total_count)
            .await
    }

    async fn start_timed_production_line(
        &self,
        db: &SqlitePool,
        tables: &config::GameDB,
        line_id: i32,
        formula_id: i32,
        count: i32,
        total_count: i32,
    ) -> Result<ProductionStart, AppError> {
        let formula = tables
            .formula
            .get(formula_id)
            .ok_or(AppError::InvalidRequest)?;
        let mut costs = scaled_formula_materials(&formula.cost_material, count);
        costs.extend(scaled_formula_materials(&formula.cost_score, count));
        let mut tx = db.begin().await?;
        let consumed = reward::consume(&mut tx, self.player_id, &costs).await?;
        let production_line = room_ob::start_production_line_in_transaction(
            &mut tx,
            self.player_id,
            line_id,
            formula_id,
            count,
        )
        .await?;
        tx.commit().await?;

        Ok(ProductionStart {
            reply: StartProductionLineReply {
                production_line: Some(production_line.into()),
            },
            consumed_item_ids: consumed.item_ids,
            consumed_currency_ids: consumed.currency_ids,
            material_changes: consumed.material_changes,
            rewards: reward::AppliedRewards::default(),
            reward_material_changes: Vec::new(),
            total_count,
        })
    }

    /// Crafts every step inside one transaction, so a later step can spend the intermediate
    /// product produced by an earlier one.
    async fn synthesize_production_steps(
        &self,
        db: &SqlitePool,
        tables: &config::GameDB,
        line_id: i32,
        steps: &[(i32, i32)],
        total_count: i32,
    ) -> Result<ProductionStart, AppError> {
        let mut consumed_item_ids = Vec::new();
        let mut consumed_currency_ids = Vec::new();
        let mut material_changes = Vec::new();
        let mut rewards = reward::AppliedRewards::default();
        let mut reward_material_changes = Vec::new();
        let (last_formula_id, last_count) = *steps.last().ok_or(AppError::InvalidRequest)?;

        let mut tx = db.begin().await?;
        for &(formula_id, count) in steps {
            let formula = tables
                .formula
                .get(formula_id)
                .ok_or(AppError::InvalidRequest)?;
            let mut costs = scaled_formula_materials(&formula.cost_material, count);
            costs.extend(scaled_formula_materials(&formula.cost_score, count));
            let consumed = reward::consume(&mut tx, self.player_id, &costs).await?;
            consumed_item_ids.extend(consumed.item_ids);
            consumed_currency_ids.extend(consumed.currency_ids);
            merge_material_changes(&mut material_changes, &consumed.material_changes);

            // Crafted output is exact. `scale_production_rewards` models the 荒原 vigor
            // bonus, which only ever applies to the timed queue, so it must not run here.
            let produce = scaled_formula_materials(&formula.produce, count);
            if !produce.is_empty() {
                merge_material_changes(&mut reward_material_changes, &produce.material_changes());
                let applied =
                    reward::apply_in_transaction(&mut tx, db, self.player_id, produce).await?;
                rewards.extend(applied);
            }
        }
        let production_line = room_ob::start_production_line_in_transaction(
            &mut tx,
            self.player_id,
            line_id,
            last_formula_id,
            last_count,
        )
        .await?;
        tx.commit().await?;

        Ok(ProductionStart {
            reply: StartProductionLineReply {
                production_line: Some(production_line.into()),
            },
            consumed_item_ids,
            consumed_currency_ids,
            material_changes,
            rewards,
            reward_material_changes,
            total_count,
        })
    }

    pub async fn gain_production_line(
        &self,
        db: &SqlitePool,
        tables: &config::GameDB,
        ids: &[i32],
    ) -> Result<ProductionGain, AppError> {
        let before = room_ob::get_production_lines(db, self.player_id, ids).await?;
        if ids
            .iter()
            .any(|id| !before.iter().any(|line| line.line_id == *id))
        {
            return Err(AppError::InvalidRequest);
        }
        let mut reward_set = reward::RewardSet::default();
        for line in &before {
            if line.finish_count <= 0 {
                continue;
            }
            let Some(formula) = tables.formula.get(line.formula_id) else {
                continue;
            };
            reward_set.extend(scaled_formula_materials(
                &formula.produce,
                line.finish_count,
            ));
        }
        let degree = current_room_building_degree(db, tables, self.player_id).await?;
        let bonus = tables.building_bonus(degree).map_or(0, |row| row.bonus);
        scale_production_rewards(&mut reward_set, 1_000 + bonus);
        let material_changes = reward_set.material_changes();
        let mut tx = db.begin().await?;
        let changed =
            room_ob::gain_production_lines_in_transaction(&mut tx, self.player_id, &before)
                .await?
                .ok_or(AppError::InvalidRequest)?;
        let rewards = reward::apply_in_transaction(&mut tx, db, self.player_id, reward_set).await?;
        tx.commit().await?;
        let production_lines = changed.into_iter().map(Into::into).collect();

        Ok(ProductionGain {
            reply: GainProductionLineReply { production_lines },
            rewards,
            material_changes,
        })
    }
}

pub(super) fn scaled_formula_materials(value: &str, count: i32) -> reward::RewardSet {
    let mut parsed = reward::parse(value);
    parsed.scale(count);
    parsed
}

pub(super) fn scale_production_rewards(rewards: &mut reward::RewardSet, permille: i32) {
    for (_, count) in &mut rewards.items {
        *count = (i64::from(*count) * i64::from(permille) / 1_000) as i32;
    }
    for (_, count) in &mut rewards.currencies {
        *count = (i64::from(*count) * i64::from(permille) / 1_000) as i32;
    }
}

/// Folds `extra` into `target`, summing the amount of every `(kind, id)` pair so a multi-step
/// craft reports each material once instead of once per step.
pub(super) fn merge_material_changes(target: &mut Vec<(u32, u32, i32)>, extra: &[(u32, u32, i32)]) {
    for &(kind, id, amount) in extra {
        match target
            .iter_mut()
            .find(|(seen_kind, seen_id, _)| *seen_kind == kind && *seen_id == id)
        {
            Some((_, _, total)) => *total = total.saturating_add(amount),
            None => target.push((kind, id, amount)),
        }
    }
}

impl RoomManager {
    pub async fn production_line_lv_up(
        &self,
        db: &SqlitePool,
        tables: &config::GameDB,
        line_id: i32,
        new_level: i32,
    ) -> Result<RoomCostUpdate<ProductionLineLvUpReply>, AppError> {
        let line = tables
            .production_line
            .get(line_id)
            .ok_or(AppError::InvalidRequest)?;
        let Some(level) = tables
            .production_line_level
            .by_group(line.level_group)
            .find(|level| level.id == new_level)
        else {
            return Err(AppError::InvalidRequest);
        };
        let costs = scaled_formula_materials(&level.cost, 1);
        let current_level = room_ob::get_production_lines(db, self.player_id, &[line_id])
            .await?
            .into_iter()
            .find(|line| line.line_id == line_id)
            .map(|line| line.level)
            .ok_or(AppError::InvalidRequest)?;
        let mut tx = db.begin().await?;
        let consumed = reward::consume(&mut tx, self.player_id, &costs).await?;
        let production_line = room_ob::set_production_line_level_in_transaction(
            &mut tx,
            self.player_id,
            line_id,
            current_level,
            new_level,
        )
        .await?
        .ok_or(AppError::InvalidRequest)?;
        tx.commit().await?;

        Ok(RoomCostUpdate {
            reply: ProductionLineLvUpReply {
                production_line: Some(production_line.into()),
            },
            consumed_item_ids: consumed.item_ids,
            consumed_currency_ids: consumed.currency_ids,
            material_changes: consumed.material_changes,
        })
    }

    pub async fn room_level_up(
        &self,
        db: &SqlitePool,
        tables: &config::GameDB,
    ) -> Result<RoomCostUpdate<RoomLevelUpReply>, AppError> {
        let current = block_packages::get_room_state(db, self.player_id)
            .await?
            .room_level;
        let next = current + 1;
        let Some(level) = tables.room_level(next) else {
            return Err(AppError::InvalidRequest);
        };
        let costs = scaled_formula_materials(&level.cost, 1);
        let mut tx = db.begin().await?;
        let consumed = reward::consume(&mut tx, self.player_id, &costs).await?;
        let production_lines =
            block_packages::level_up_room_in_transaction(&mut tx, self.player_id, current, next)
                .await?
                .ok_or(AppError::InvalidRequest)?
                .into_iter()
                .map(Into::into)
                .collect();
        tx.commit().await?;

        Ok(RoomCostUpdate {
            reply: RoomLevelUpReply {
                room_level: Some(next),
                production_lines,
            },
            consumed_item_ids: consumed.item_ids,
            consumed_currency_ids: consumed.currency_ids,
            material_changes: consumed.material_changes,
        })
    }

    pub async fn production_line_accelerate(
        &self,
        db: &SqlitePool,
        line_id: i32,
    ) -> Result<ProductionLineAccelerateReply, AppError> {
        Ok(ProductionLineAccelerateReply {
            production_line: Some(
                room_ob::accelerate_production_line(db, self.player_id, line_id)
                    .await?
                    .into(),
            ),
        })
    }
}
