use std::collections::HashMap;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
pub struct Durations {
    version: u32,
    items: HashMap<String, Recipe>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Recipe {
    pub name: String,
    base_seconds: i64,
}

#[derive(Deserialize, Serialize)]
pub struct SavedRecipe {
    pub version: u32,
    pub recipe: Recipe,
}

impl Durations {
    pub fn load() -> Result<Self> {
        let table: Self = serde_json::from_str(include_str!("../data/forge-durations.json"))?;
        ensure!(
            table.version > 0 && !table.items.is_empty(),
            "invalid Forge duration table"
        );
        for (id, recipe) in &table.items {
            ensure!(
                !recipe.name.trim().is_empty()
                    && (1..=i64::MAX / 1_000_000).contains(&recipe.base_seconds),
                "invalid Forge recipe for {id}"
            );
        }
        Ok(table)
    }

    pub fn get(&self, item_id: &str) -> Option<SavedRecipe> {
        self.items.get(item_id).map(|recipe| SavedRecipe {
            version: self.version,
            recipe: recipe.clone(),
        })
    }
}

impl Recipe {
    pub fn base_ms(&self) -> i64 {
        self.base_seconds * 1000
    }

    pub fn adjusted_ms(&self, level: i64) -> i64 {
        // Durations are whole seconds, so permille arithmetic is exact in milliseconds.
        self.base_seconds * (1000 - quick_forge_permille(level))
    }
}

pub fn quick_forge_permille(level: i64) -> i64 {
    match level {
        1..=19 => 100 + 5 * level,
        20.. => 300,
        _ => 0,
    }
}
