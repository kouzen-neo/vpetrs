# VPetRust Gameplay Formulas

Reference formulas implemented in `vpet-core`, ported from `GameSave_VPet.cs`, `MainLogic.cs` and `ExtensionFunction.cs`:

## 1. Leveling & Stat Caps

- **Experience to next level:** `LevelUpNeed = 200 * Level - 100` (`100` at Level 1).
- **Likability cap:** starts at `100.0`, increases by `+10.0` per level-up; overflow above `LikabilityMax` converts `1:1` into `Health`.
- **Stamina / Hunger / Thirst cap (`StrengthMax`):**
  `max(1, (100 + floor((Level * (1 + LevelMax))^0.75) * 4) * (1 + attr_limit_strength))`
- **Mood cap (`FeelingMax`):**
  `max(1, (100 + floor((Level * (1 + LevelMax))^0.75) * 2) * (1 + attr_limit_feeling))`
- **Health:** clamped to `[0.0, 100.0]`. Negative `StrengthFood` or `StrengthDrink` spills directly into `Health`; negative `Feeling` splits `50% / 50%` into `Health` and `Likability`.

## 2. Feeding & Buffered Digestion (`StoreTake`)

- Consuming a `FoodEffect` deducts `1` item from inventory if owned, otherwise spends `price` from `money`.
- `Exp`, `Feeling`, `Health`, and `Likability` apply immediately, scaled by the active buffs. Buffs granted by a food (`text/Buff.lps`) already count for that food.
- `Strength`, `StrengthFood`, and `StrengthDrink` split `50%` immediate + `50%` into `store_*` pools.
- Every logic step, `store_take()` transfers `10%` of each `store_*` pool into the active stat (snapping to `0` once `|store| < 1.0`).

## 3. Condition Mode (`CalMode`)

1. `realhel = 60 - (feeling >= 80 ? 12 : 0) - (likability >= 80 ? 12 : likability >= 40 ? 6 : 0)`. The mood is compared as an absolute value, like upstream.
2. If `health <= realhel / 2` -> `ModeType::Ill`; else if `health <= realhel` -> `ModeType::PoorCondition`.
3. `realfel = 0.90 - (likability >= 80 ? 0.20 : likability >= 40 ? 0.10 : 0.0)`
4. If `feeling / feeling_max >= realfel` -> `ModeType::Happy`; else if `<= realfel / 2` -> `ModeType::PoorCondition`; else `ModeType::Nomal`.

## 4. Logic Step

One step runs every 15 simulated seconds at any `tick_hz` and counts as `0.05` "minutes" (`TIME_PASS`) in the formulas below. `max` is `StrengthMax`.

- **Idle:** hunger and thirst fall steadily. Above `50%` of `max` they fall faster but restore stamina, above `75%` they can restore health, and at `25%` or less they cost health.
- **Asleep:** stamina, food, and drink recover slowly; health recovers while food is at `75%` or more.
- **Mood:** drops when nobody has interacted with the pet for over a minute, faster the longer it lasts.

## 5. Work, Study, and Play

- On loading, every activity is balanced like upstream's `FixOverLoad`: the reward per step follows from its food, drink, and mood cost, so the `MoneyBase` in the pack is only a hint.
- Each step has an efficiency from `0.4` to `1.1`. Food and drink each add `0.4` (`0.2` to `0.3` at `25%` of `max` or less) and another `0.1` from `60%`; spare stamina adds `0.1`.
- `earned = 0.05 * MoneyBase * (2 * efficiency - 0.5)`, so a well-fed pet earns `1.7x` and a starving one `0.3x`. Work pays money; study and play give experience.
- Finishing adds `earned * FinishBonus`. Stopping early keeps what was earned so far. An ill pet stops by itself.

The store sells holiday foods only in the 30 days from their holiday on.

## 6. Differences From Upstream

- Experience never drops below `0`.
- Eating the same food repeatedly is not penalized.
