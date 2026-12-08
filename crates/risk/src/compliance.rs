//! Pure pre-trade compliance rules. No I/O, no clock, no storage.
//! Callers map a missing position to net 0. Admin has no bypass of the restricted list.
//! Blocks run first. The hold test runs last, and only in the placement phase.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Placement,
    Trigger,
    Approval,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Rule {
    NoInstrumentClass(String),
    NoAssetClass(String),
    LongOnly,
}

impl Rule {
    pub fn id(&self) -> String {
        match self {
            Rule::NoInstrumentClass(c) => format!("rule:no_instrument_class:{c}"),
            Rule::NoAssetClass(c) => format!("rule:no_asset_class:{c}"),
            Rule::LongOnly => "rule:long_only".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restriction {
    Block,
    AllowGroups { caller_in_group: bool },
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderFacts {
    pub buy: bool,
    pub quantity: f64,
    pub net_position: f64,
    /// Open sell quantity that is already working.
    pub working_sell: f64,
    pub instrument_class: String,
    pub asset_class: String,
    /// None when the order cannot be valued.
    pub notional: Option<f64>,
    pub strategy: bool,
    pub flatten: bool,
    pub grouped: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ComplianceInput {
    pub phase: Phase,
    pub facts: OrderFacts,
    pub restriction: Option<Restriction>,
    pub rules: Vec<Rule>,
    pub threshold: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Pass { checked: Vec<String> },
    Block { rule_id: String, message: String },
    Hold { reason: String },
}

/// True when the order only shrinks the position and does not flip it through zero.
pub fn reduces_only(buy: bool, quantity: f64, net_position: f64) -> bool {
    if buy {
        net_position < 0.0 && quantity <= -net_position
    } else {
        net_position > 0.0 && quantity <= net_position
    }
}

fn block(rule_id: &str, message: &str) -> Decision {
    Decision::Block { rule_id: rule_id.to_string(), message: message.to_string() }
}

pub fn evaluate(input: &ComplianceInput) -> Decision {
    let f = &input.facts;
    let mut checked = Vec::new();

    // Bad numbers fail closed.
    if !(f.quantity.is_finite() && f.quantity > 0.0)
        || !f.net_position.is_finite()
        || !f.working_sell.is_finite()
    {
        return block("invalid_input", "order quantity or position is not a valid number");
    }

    // A closing order skips the restricted list and the class rules.
    // Working sells do not count here.
    let closes = reduces_only(f.buy, f.quantity, f.net_position);
    if !closes {
        match input.restriction {
            Some(Restriction::Block) => {
                return block("restricted:block", "instrument is on the restricted list");
            }
            Some(Restriction::AllowGroups { caller_in_group: false }) => {
                return block(
                    "restricted:allow_groups",
                    "instrument is restricted to named groups",
                );
            }
            Some(Restriction::AllowGroups { caller_in_group: true }) => {
                checked.push("restricted:allow_groups".to_string());
            }
            None => {}
        }
    }
    for rule in &input.rules {
        let hit = match rule {
            Rule::NoInstrumentClass(c) => !closes && *c == f.instrument_class,
            Rule::NoAssetClass(c) => !closes && *c == f.asset_class,
            // Long only always runs. Working sells count: they may fill first.
            Rule::LongOnly => !f.buy && f.quantity + f.working_sell > f.net_position.max(0.0),
        };
        if hit {
            let message = match rule {
                Rule::LongOnly => {
                    "long only: working sell orders count, cancel a working sell or stop first"
                }
                _ => "portfolio rule refuses this order",
            };
            return block(&rule.id(), message);
        }
        if !closes || *rule == Rule::LongOnly {
            checked.push(rule.id());
        }
    }

    // Only a new order can wait. Flatten and closing orders never wait.
    if let (Phase::Placement, Some(limit), false, false) = (input.phase, input.threshold, f.flatten, closes) {
        let wait = match f.notional.filter(|n| n.is_finite()) {
            None => Some("cannot value the order for approval".to_string()),
            Some(n) if n > limit => Some(format!("notional {n} is above the approval threshold {limit}")),
            Some(_) => {
                checked.push("approval_threshold".to_string());
                None
            }
        };
        // An order that would wait but cannot: a strategy order or a group member.
        if let Some(reason) = wait {
            if f.strategy {
                return block("approval_required", "strategy orders cannot wait for approval");
            }
            if f.grouped {
                return block("approval_needs_plain_order", "grouped orders cannot wait for approval");
            }
            return Decision::Hold { reason };
        }
    }

    Decision::Pass { checked }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> OrderFacts {
        OrderFacts {
            buy: true,
            quantity: 5.0,
            net_position: 0.0,
            working_sell: 0.0,
            instrument_class: "SPOT".into(),
            asset_class: "CRYPTO".into(),
            notional: Some(100.0),
            strategy: false,
            flatten: false,
            grouped: false,
        }
    }

    fn input(f: OrderFacts) -> ComplianceInput {
        ComplianceInput {
            phase: Phase::Placement,
            facts: f,
            restriction: None,
            rules: vec![],
            threshold: None,
        }
    }

    fn block_id(d: Decision) -> String {
        match d {
            Decision::Block { rule_id, .. } => rule_id,
            other => panic!("expected block, got {other:?}"),
        }
    }

    #[test]
    fn an_unpriced_strategy_or_group_order_is_blocked_not_held() {
        let mut f = facts();
        f.notional = None;
        f.strategy = true;
        let mut i = input(f);
        i.threshold = Some(10.0);
        assert_eq!(block_id(evaluate(&i)), "approval_required");
        i.facts.strategy = false;
        i.facts.grouped = true;
        assert_eq!(block_id(evaluate(&i)), "approval_needs_plain_order");
        i.facts.grouped = false;
        assert!(matches!(evaluate(&i), Decision::Hold { .. }));
    }

    #[test]
    fn a_blocked_instrument_refuses_new_exposure() {
        let mut i = input(facts());
        i.restriction = Some(Restriction::Block);
        assert_eq!(block_id(evaluate(&i)), "restricted:block");
    }

    #[test]
    fn a_close_is_never_blocked() {
        let mut f = facts();
        f.buy = false;
        f.instrument_class = "OPTION".into();
        f.net_position = 5.0;
        let mut i = input(f);
        i.restriction = Some(Restriction::Block);
        i.rules = vec![Rule::NoInstrumentClass("OPTION".into())];
        assert_eq!(evaluate(&i), Decision::Pass { checked: vec![] });
    }

    #[test]
    fn a_flip_through_zero_is_not_a_close() {
        let mut f = facts();
        f.buy = false;
        f.quantity = 8.0;
        f.net_position = 5.0;
        let mut i = input(f);
        i.restriction = Some(Restriction::Block);
        assert_eq!(block_id(evaluate(&i)), "restricted:block");
    }

    #[test]
    fn allow_list_passes_a_member_and_blocks_others() {
        let mut i = input(facts());
        i.restriction = Some(Restriction::AllowGroups { caller_in_group: true });
        match evaluate(&i) {
            Decision::Pass { checked } => {
                assert!(checked.contains(&"restricted:allow_groups".to_string()))
            }
            other => panic!("expected pass, got {other:?}"),
        }
        i.restriction = Some(Restriction::AllowGroups { caller_in_group: false });
        assert_eq!(block_id(evaluate(&i)), "restricted:allow_groups");
    }

    #[test]
    fn no_instrument_class_blocks_that_class_only() {
        let mut f = facts();
        f.instrument_class = "OPTION".into();
        let mut i = input(f);
        i.rules = vec![Rule::NoInstrumentClass("OPTION".into())];
        assert_eq!(block_id(evaluate(&i)), "rule:no_instrument_class:OPTION");
        i.facts.instrument_class = "SPOT".into();
        assert!(matches!(evaluate(&i), Decision::Pass { .. }));
    }

    #[test]
    fn long_only_counts_working_sells() {
        let mut f = facts();
        f.buy = false;
        f.net_position = 10.0;
        f.working_sell = 6.0;
        f.quantity = 5.0;
        let mut i = input(f);
        i.rules = vec![Rule::LongOnly];
        assert_eq!(block_id(evaluate(&i)), "rule:long_only");
        i.facts.quantity = 4.0;
        assert!(matches!(evaluate(&i), Decision::Pass { .. }));
        i.facts.buy = true;
        i.facts.quantity = 50.0;
        assert!(matches!(evaluate(&i), Decision::Pass { .. }));
    }

    fn held(phase: Phase, notional: f64) -> ComplianceInput {
        let mut f = facts();
        f.notional = Some(notional);
        let mut i = input(f);
        i.phase = phase;
        i.threshold = Some(1000.0);
        i
    }

    #[test]
    fn hold_above_threshold_in_placement() {
        assert!(matches!(evaluate(&held(Phase::Placement, 1500.0)), Decision::Hold { .. }));
        assert!(matches!(evaluate(&held(Phase::Placement, 1000.0)), Decision::Pass { .. }));
    }

    #[test]
    fn unvalued_order_is_held_when_a_threshold_exists() {
        let mut i = held(Phase::Placement, 0.0);
        i.facts.notional = None;
        match evaluate(&i) {
            Decision::Hold { reason } => assert!(reason.contains("cannot value")),
            other => panic!("expected hold, got {other:?}"),
        }
    }

    #[test]
    fn trigger_and_approval_never_hold() {
        for p in [Phase::Trigger, Phase::Approval] {
            assert!(matches!(evaluate(&held(p, 1500.0)), Decision::Pass { .. }));
        }
    }

    fn closing(mut i: ComplianceInput) -> ComplianceInput {
        i.facts.buy = false;
        i.facts.net_position = 10.0;
        i.facts.quantity = 5.0;
        i
    }

    #[test]
    fn a_closing_order_over_the_threshold_is_not_held() {
        assert!(matches!(evaluate(&closing(held(Phase::Placement, 1500.0))), Decision::Pass { .. }));
    }

    #[test]
    fn a_closing_order_that_cannot_be_valued_is_not_held() {
        let mut i = closing(held(Phase::Placement, 0.0));
        i.facts.notional = None;
        assert!(matches!(evaluate(&i), Decision::Pass { .. }));
    }

    #[test]
    fn an_opening_order_is_still_held() {
        let mut i = held(Phase::Placement, 1500.0);
        i.facts.buy = false;
        i.facts.net_position = 2.0;
        assert!(matches!(evaluate(&i), Decision::Hold { .. }));
    }

    #[test]
    fn flatten_is_never_held() {
        let mut i = held(Phase::Placement, 1500.0);
        i.facts.flatten = true;
        assert!(matches!(evaluate(&i), Decision::Pass { .. }));
    }

    #[test]
    fn strategy_over_threshold_is_blocked_not_held() {
        let mut i = held(Phase::Placement, 1500.0);
        i.facts.strategy = true;
        assert_eq!(block_id(evaluate(&i)), "approval_required");
    }

    #[test]
    fn a_grouped_order_over_threshold_is_blocked() {
        let mut i = held(Phase::Placement, 1500.0);
        i.facts.grouped = true;
        assert_eq!(block_id(evaluate(&i)), "approval_needs_plain_order");
    }

    fn sell_of_long_ten_with_working_stop() -> ComplianceInput {
        let mut f = facts();
        f.buy = false;
        f.quantity = 10.0;
        f.net_position = 10.0;
        f.working_sell = 10.0;
        input(f)
    }

    #[test]
    fn a_close_passes_a_block_even_with_working_sells() {
        let mut i = sell_of_long_ten_with_working_stop();
        i.restriction = Some(Restriction::Block);
        assert_eq!(evaluate(&i), Decision::Pass { checked: vec![] });
    }

    #[test]
    fn long_only_blocks_a_close_that_working_sells_oversell() {
        let mut i = sell_of_long_ten_with_working_stop();
        i.rules = vec![Rule::LongOnly];
        match evaluate(&i) {
            Decision::Block { rule_id, message } => {
                assert_eq!(rule_id, "rule:long_only");
                assert!(message.contains("working sell"));
            }
            other => panic!("expected block, got {other:?}"),
        }
    }

    #[test]
    fn long_only_blocks_a_sell_from_a_short() {
        let mut f = facts();
        f.buy = false;
        f.quantity = 2.0;
        f.net_position = -3.0;
        let mut i = input(f);
        i.rules = vec![Rule::LongOnly];
        assert_eq!(block_id(evaluate(&i)), "rule:long_only");
    }

    #[test]
    fn long_only_passes_a_buy_to_cover() {
        let mut f = facts();
        f.quantity = 2.0;
        f.net_position = -3.0;
        let mut i = input(f);
        i.rules = vec![Rule::LongOnly];
        assert!(matches!(evaluate(&i), Decision::Pass { .. }));
    }

    #[test]
    fn bad_numbers_fail_closed() {
        for q in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let mut i = input(facts());
            i.facts.quantity = q;
            assert_eq!(block_id(evaluate(&i)), "invalid_input");
        }
        let mut i = input(facts());
        i.facts.net_position = f64::NAN;
        assert_eq!(block_id(evaluate(&i)), "invalid_input");
        let mut i = input(facts());
        i.facts.working_sell = f64::INFINITY;
        assert_eq!(block_id(evaluate(&i)), "invalid_input");
    }

    #[test]
    fn a_non_finite_notional_is_held() {
        let mut i = held(Phase::Placement, 0.0);
        i.facts.notional = Some(f64::NAN);
        assert!(matches!(evaluate(&i), Decision::Hold { .. }));
    }

    #[test]
    fn no_settings_pass_with_nothing_checked() {
        assert_eq!(evaluate(&input(facts())), Decision::Pass { checked: vec![] });
    }
}
