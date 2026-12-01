use super::*;

fn row(id: &str, name: &str, aliases: &[&str], efforts: &[&str]) -> CatalogModel {
    CatalogModel {
        id: id.into(),
        display_name: name.into(),
        other_names: vec![],
        aliases: aliases.iter().map(|alias| (*alias).to_owned()).collect(),
        efforts: efforts.iter().map(|level| (*level).to_owned()).collect(),
        default_effort: None,
        hidden: false,
    }
}

/// The rows of the Claude Code 2.1.300 `list_models` catalog of 2026-10-15, with `fable` added
/// from Claude Code's documentation.
fn claude() -> Catalog {
    Catalog {
        models: vec![
            row(
                "claude-opus-5-5",
                "Opus 5.5",
                &["default", "opus"],
                &CLAUDE_EFFORTS,
            ),
            row("claude-fable-5-1", "Fable 5.1", &[], &CLAUDE_EFFORTS),
            row(
                "claude-sonnet-5-5",
                "Sonnet 5.5",
                &["sonnet"],
                &CLAUDE_EFFORTS,
            ),
            row("claude-haiku-5-5", "Haiku 5.5", &["haiku"], &CLAUDE_EFFORTS),
        ],
    }
    .with_documented_aliases(af_provider_api::CLAUDE_AUTHORITY)
}

/// The rows of the codex-cli 0.162.1 `model/list` catalog of 2026-10-15.
fn codex() -> Catalog {
    let all = ["low", "medium", "high", "xhigh", "max", "ultra"];
    Catalog {
        models: vec![
            row("gpt-6.1-sol", "GPT-6.1-Sol", &[], &all),
            row("gpt-6-astra", "GPT-6-Astra", &[], &all),
            row("gpt-6-sol", "GPT-6-Sol", &[], &all),
            row("gpt-6-luna", "GPT-6-Luna", &[], &all[..5]),
            row("gpt-5.6-sol", "GPT-5.6-Sol", &[], &all[..4]),
        ],
    }
}

#[test]
fn the_documented_alias_is_added_beside_the_catalogs_own() {
    let catalog = claude();
    assert_eq!(catalog.alias("fable").unwrap().id, "claude-fable-5-1");
    assert_eq!(catalog.alias("default").unwrap().id, "claude-opus-5-5");
    // An alias the catalog already lists is not added twice.
    assert_eq!(
        catalog.model("claude-opus-5-5").unwrap().aliases,
        ["default", "opus"]
    );
}

#[test]
fn static_rules_refuse_aliases_misspellings_unversioned_ids_and_unknown_efforts() {
    let refused = |kind, model, effort| check_static(kind, model, Some(effort)).unwrap_err();
    let alias = refused(af_provider_api::CLAUDE_AUTHORITY, "fable", "xhigh");
    assert_eq!(
        alias.rule,
        Rule::Alias {
            exact: "claude-fable-5-1".into(),
            documented: true
        }
    );
    assert_eq!(alias.nearest, ["claude-fable-5-1"]);
    assert_eq!(
        refused(af_provider_api::CLAUDE_AUTHORITY, "Opus", "high").rule,
        Rule::Alias {
            exact: "claude-opus-5-5".into(),
            documented: true
        }
    );
    let misspelled = refused(
        af_provider_api::CLAUDE_AUTHORITY,
        "claude-fable-5.1",
        "xhigh",
    );
    assert_eq!(misspelled.rule, Rule::Misspelled);
    assert_eq!(misspelled.nearest, ["claude-fable-5-1"]);
    for model in ["claude-opus", "claude-opus-latest", "gpt"] {
        let kind = if model == "gpt" {
            af_provider_api::CODEX_AUTHORITY
        } else {
            af_provider_api::CLAUDE_AUTHORITY
        };
        assert_eq!(
            refused(kind, model, "high").rule,
            Rule::Unversioned,
            "{model}"
        );
    }
    assert_eq!(
        refused(af_provider_api::CLAUDE_AUTHORITY, "claude-opus", "high").nearest,
        ["claude-opus-5-5"]
    );
    let effort = refused(
        af_provider_api::CLAUDE_AUTHORITY,
        "claude-fable-5-1",
        "ultra",
    );
    assert_eq!(effort.rule, Rule::EffortVocabulary);
    assert!(
        effort
            .fact(
                af_provider_api::CLAUDE_AUTHORITY,
                "claude-fable-5-1",
                Some("ultra")
            )
            .ends_with("low, medium, high, xhigh, max"),
    );
    assert_eq!(
        refused(
            af_provider_api::CLAUDE_AUTHORITY,
            "claude-fable-5-1",
            "xhihg"
        )
        .nearest,
        ["xhigh"]
    );
    // G first: a value outside it is refused with G's words whatever else it fails.
    assert_eq!(
        refused(af_provider_api::CLAUDE_AUTHORITY, "fable@home", "ultra").rule,
        Rule::NotPrintable { option: "--model" }
    );
    assert_eq!(
        refused(af_provider_api::CLAUDE_AUTHORITY, "claude-fable-5-1", "a b").rule,
        Rule::NotPrintable { option: "--effort" }
    );
    for (kind, model, effort) in [
        (
            af_provider_api::CLAUDE_AUTHORITY,
            "claude-fable-5-1",
            "xhigh",
        ),
        (af_provider_api::CLAUDE_AUTHORITY, "claude-opus-4-8", "max"),
        (
            af_provider_api::CLAUDE_AUTHORITY,
            "us.anthropic.claude-opus-5-5-v1:0",
            "high",
        ),
        (af_provider_api::CODEX_AUTHORITY, "gpt-6-sol", "ultra"),
        (af_provider_api::CODEX_AUTHORITY, "gpt-6-sol", "high"),
    ] {
        assert_eq!(check_static(kind, model, Some(effort)), Ok(()), "{model}");
    }
    assert_eq!(
        check_static(af_provider_api::CLAUDE_AUTHORITY, "claude-fable-5-1", None),
        Ok(())
    );
}

#[test]
fn catalog_rules_confirm_listed_pairs_and_accept_custom_ids_as_unverified() {
    let (claude, codex) = (claude(), codex());
    let verdict = |kind, catalog, model, effort| check(kind, catalog, model, Some(effort));
    assert_eq!(
        verdict(
            af_provider_api::CLAUDE_AUTHORITY,
            Some(&claude),
            "claude-fable-5-1",
            "xhigh"
        ),
        Verdict::Ok
    );
    assert_eq!(
        verdict(
            af_provider_api::CODEX_AUTHORITY,
            Some(&codex),
            "gpt-6-sol",
            "ultra"
        ),
        Verdict::Ok
    );
    assert_eq!(
        verdict(
            af_provider_api::CLAUDE_AUTHORITY,
            Some(&claude),
            "claude-opus-4-8",
            "high"
        ),
        Verdict::Unverified
    );
    assert_eq!(
        verdict(
            af_provider_api::CLAUDE_AUTHORITY,
            None,
            "claude-fable-5-1",
            "xhigh"
        ),
        Verdict::Unverified
    );
    let Verdict::Refused(luna) = verdict(
        af_provider_api::CODEX_AUTHORITY,
        Some(&codex),
        "gpt-6-luna",
        "ultra",
    ) else {
        panic!("gpt-6-luna lists no ultra");
    };
    assert_eq!(
        luna.label(
            af_provider_api::CODEX_AUTHORITY,
            "gpt-6-luna",
            Some("ultra")
        ),
        "effort not listed: low, medium, high, xhigh, max"
    );
    let Verdict::Refused(default) = verdict(
        af_provider_api::CLAUDE_AUTHORITY,
        Some(&claude),
        "default",
        "high",
    ) else {
        panic!("default is an alias");
    };
    assert_eq!(
        default.label(af_provider_api::CLAUDE_AUTHORITY, "default", Some("high")),
        "alias -> claude-opus-5-5"
    );
    let Verdict::Refused(near) = verdict(
        af_provider_api::CLAUDE_AUTHORITY,
        Some(&claude),
        "claude-fabel-5-1",
        "high",
    ) else {
        panic!("a near miss of a listed ID");
    };
    assert_eq!(near.rule, Rule::Misspelled);
    assert_eq!(near.nearest[0], "claude-fable-5-1");
    assert_eq!(
        Verdict::Unverified.label(af_provider_api::CLAUDE_AUTHORITY, "x-1", None),
        "unverified against the catalog"
    );
}

#[test]
fn resolve_reads_every_human_spelling_and_never_substitutes() {
    let (claude, codex) = (claude(), codex());
    assert_eq!(
        resolve(af_provider_api::CLAUDE_AUTHORITY, &claude, "Fable 5.1"),
        Resolution::DisplayName {
            id: "claude-fable-5-1".into()
        }
    );
    assert_eq!(
        resolve(af_provider_api::CLAUDE_AUTHORITY, &claude, "fable"),
        Resolution::Alias {
            id: "claude-fable-5-1".into()
        }
    );
    assert_eq!(
        resolve(
            af_provider_api::CLAUDE_AUTHORITY,
            &claude,
            "claude-fable-5-1"
        ),
        Resolution::Exact {
            id: "claude-fable-5-1".into()
        }
    );
    assert_eq!(
        resolve(
            af_provider_api::CLAUDE_AUTHORITY,
            &claude,
            "claude-fable-5.1"
        ),
        Resolution::Misspelled {
            nearest: vec!["claude-fable-5-1".into()]
        }
    );
    assert_eq!(
        resolve(
            af_provider_api::CLAUDE_AUTHORITY,
            &claude,
            "claude-opus-4-8"
        ),
        Resolution::NotListed { rule: None }
    );
    assert!(matches!(
        resolve(af_provider_api::CLAUDE_AUTHORITY, &claude, "claude-opus"),
        Resolution::NotListed { rule: Some(_) }
    ));
    assert_eq!(
        resolve(af_provider_api::CODEX_AUTHORITY, &codex, "GPT-6 Sol"),
        Resolution::FamilyVersion {
            id: "gpt-6-sol".into()
        }
    );
    assert_eq!(
        resolve(af_provider_api::CLAUDE_AUTHORITY, &claude, "Sonnet 5.5"),
        Resolution::DisplayName {
            id: "claude-sonnet-5-5".into()
        }
    );
    assert_eq!(
        resolve(af_provider_api::CLAUDE_AUTHORITY, &claude, "Haiku 5 5"),
        Resolution::FamilyVersion {
            id: "claude-haiku-5-5".into()
        }
    );
}

#[test]
fn every_refusal_names_the_provider_the_fact_the_nearest_spellings_and_the_command() {
    let provider = ProviderRef {
        id: Some("claude-work"),
        kind: af_provider_api::CLAUDE_AUTHORITY,
    };
    let alias =
        check_static(af_provider_api::CLAUDE_AUTHORITY, "fable", Some("xhigh")).unwrap_err();
    let hint = alias.hint(provider, "fable", Some("xhigh"));
    for part in [
        "af refused the binding of model fable (effort xhigh) for Provider claude-work (claude) \
         (model_not_accepted)",
        "the exact ID claude-fable-5-1",
        "af binds exact IDs",
        "nearest accepted spellings: claude-fable-5-1",
        "`af provider models claude-work` (token-free)",
    ] {
        assert!(hint.contains(part), "{part}: {hint}");
    }
    let effort = check_static(
        af_provider_api::CLAUDE_AUTHORITY,
        "claude-fable-5-1",
        Some("ultra"),
    )
    .unwrap_err();
    let hint = effort.hint(provider, "claude-fable-5-1", Some("ultra"));
    assert!(
        hint.contains(
            "the effort level `ultra` is not one Claude Code accepts: low, medium, high, xhigh, max"
        ),
        "{hint}"
    );
    // A package parser knows only the kind.
    let unknown = ProviderRef {
        id: None,
        kind: af_provider_api::CODEX_AUTHORITY,
    };
    let hint = check_static(af_provider_api::CODEX_AUTHORITY, "gpt", Some("high"))
        .unwrap_err()
        .hint(unknown, "gpt", Some("high"));
    assert!(hint.contains("for a codex Provider"), "{hint}");
    assert!(hint.contains(VERSIONED_RULE), "{hint}");
    assert!(hint.contains("`af provider models` (token-free)"), "{hint}");
    // A value outside G is never echoed, only its length.
    let outside = check_static(
        af_provider_api::CLAUDE_AUTHORITY,
        "/Users/alice/keys-1",
        Some("high"),
    )
    .unwrap_err();
    let hint = outside.hint(provider, "/Users/alice/keys-1", Some("high"));
    assert!(hint.contains("its --model value (19 bytes)"), "{hint}");
    assert!(
        !hint.contains("alice") && !hint.contains("versioned"),
        "{hint}"
    );
}

#[test]
fn nearest_spellings_share_a_family_or_are_two_edits_away() {
    let ids = ["gpt-6.1-sol", "gpt-6-sol", "gpt-6-luna", "gpt-5.6-sol"];
    assert_eq!(
        nearest_of(ids.into_iter(), "gpt-6.2-sol"),
        ["gpt-6.1-sol", "gpt-5.6-sol", "gpt-6-sol"]
    );
    assert_eq!(nearest_of(ids.into_iter(), "gpt-6-lunar"), ["gpt-6-luna"]);
    assert!(nearest_of(ids.into_iter(), "claude-opus-5-5").is_empty());
    assert_eq!(distance("kitten", "sitting"), 3);
    assert_eq!(distance("", "abc"), 3);
}

#[test]
fn pi_keeps_its_unversioned_catalog_ids_and_effort_vocabulary() {
    let kind = af_provider_api::PI_AUTHORITY;
    assert_eq!(kind.name(), "pi");
    assert_eq!(
        kind.efforts(),
        ["off", "minimal", "low", "medium", "high", "xhigh", "max"]
    );
    let catalog = Catalog {
        models: vec![
            row("custom", "Custom", &["default"], kind.efforts()),
            row("vendor/model", "Routed model", &[], kind.efforts()),
        ],
    };
    for effort in kind.efforts() {
        for model in ["custom", "vendor/model"] {
            assert_eq!(check_static(kind, model, Some(effort)), Ok(()));
            assert_eq!(check(kind, None, model, Some(effort)), Verdict::Unverified);
            assert_eq!(
                check(kind, Some(&catalog), model, Some(effort)),
                Verdict::Ok
            );
        }
    }
    assert_eq!(
        check_static(kind, "custom", Some("ultra"))
            .unwrap_err()
            .rule,
        Rule::EffortVocabulary
    );
    let Verdict::Refused(missing) = check(kind, Some(&catalog), "unlisted", None) else {
        panic!("Pi requires the catalog to list the exact ID");
    };
    assert_eq!(missing.rule, Rule::Misspelled);
    assert!(missing.nearest.is_empty());
    let Verdict::Refused(alias) = check(kind, Some(&catalog), "default", None) else {
        panic!("Pi catalog aliases are refused without substitution");
    };
    assert_eq!(
        alias.rule,
        Rule::Alias {
            exact: "custom".into(),
            documented: false
        }
    );
    assert_eq!(
        check_static(kind, "../vendor/model", None)
            .unwrap_err()
            .rule,
        Rule::NotPrintable { option: "--model" }
    );
    for native in [
        af_provider_api::CLAUDE_AUTHORITY,
        af_provider_api::CODEX_AUTHORITY,
    ] {
        assert_eq!(
            check_static(native, "vendor/model", None).unwrap_err().rule,
            Rule::NotPrintable { option: "--model" }
        );
    }
}

#[test]
fn binding_refusals_preserve_exact_words_for_all_provider_kinds() {
    for (kind, model, effort, expected) in [
        (
            af_provider_api::CLAUDE_AUTHORITY,
            "fable",
            "xhigh",
            "af refused the binding of model fable (effort xhigh) for Provider work (claude) \
          (model_not_accepted): `fable` is an alias that Claude Code's documentation says \
          resolves to the exact ID claude-fable-5-1 today, and af binds exact IDs, never an alias; \
          nearest accepted spellings: claude-fable-5-1; the spellings this Provider accepts: \
          `af provider models work` (token-free); next: bind an exact model ID and an effort \
          level this Provider lists, then rerun; only the charged `af provider doctor` proves \
          that the Provider runs it",
        ),
        (
            af_provider_api::CODEX_AUTHORITY,
            "gpt-6-sol",
            "off",
            "af refused the binding of model gpt-6-sol (effort off) for Provider work (codex) \
          (model_not_accepted): the effort level `off` is not one Codex accepts: low, medium, \
          high, xhigh, max, ultra; the spellings this Provider accepts: `af provider models work` \
          (token-free); next: bind an exact model ID and an effort level this Provider lists, \
          then rerun; only the charged `af provider doctor` proves that the Provider runs it",
        ),
        (
            af_provider_api::PI_AUTHORITY,
            "custom",
            "ultra",
            "af refused the binding of model custom (effort ultra) for Provider work (pi) \
          (model_not_accepted): the effort level `ultra` is not one Pi SDK accepts: off, minimal, \
          low, medium, high, xhigh, max; the spellings this Provider accepts: \
          `af provider models work` (token-free); next: bind an exact model ID and an effort \
          level this Provider lists, then rerun; only the charged `af provider doctor` proves \
          that the Provider runs it",
        ),
    ] {
        let refusal = check_static(kind, model, Some(effort)).unwrap_err();
        assert_eq!(
            refusal.hint(
                ProviderRef {
                    id: Some("work"),
                    kind
                },
                model,
                Some(effort)
            ),
            expected,
        );
    }
}

#[test]
fn pi_static_rules_accept_sdk_cloud_and_routed_ids_without_widening_native_cli_grammar() {
    for model in [
        "amazon.nova-lite-v1:0",
        "~anthropic/claude-fable-latest",
        "team/model@version",
        "k3.1-pro",
    ] {
        assert!(
            check_static(af_provider_api::PI_AUTHORITY, model, Some("high")).is_ok(),
            "{model}"
        );
    }
    for model in ["~anthropic/claude-fable-latest", "team/model@version"] {
        assert!(check_static(af_provider_api::CODEX_AUTHORITY, model, Some("high")).is_err());
        assert!(check_static(af_provider_api::CLAUDE_AUTHORITY, model, Some("high")).is_err());
    }
    for model in ["../secret", "/absolute/model", "model;command", ""] {
        assert!(check_static(af_provider_api::PI_AUTHORITY, model, Some("high")).is_err());
    }
    assert!(
        check_static(
            af_provider_api::PI_AUTHORITY,
            "k3.1-pro",
            Some("unsupported")
        )
        .is_err()
    );
}

#[test]
fn antigravity_static_and_catalog_rules_accept_exact_versioned_ids_and_efforts() {
    let kind = af_provider_api::ANTIGRAVITY_AUTHORITY;
    assert_eq!(kind.name(), "antigravity");
    assert_eq!(kind.efforts(), ["low", "medium", "high", "xhigh", "max"]);

    let catalog = Catalog {
        models: vec![
            row(
                "gemini-4-neon-high",
                "Gemini 4 Neon (High)",
                &[],
                &["low", "medium", "high", "xhigh"],
            ),
            row(
                "claude-sonnet-4-6",
                "Claude Sonnet 4.6",
                &[],
                &["low", "medium", "high", "xhigh"],
            ),
        ],
    };
    assert_eq!(
        check_static(kind, "gemini-4-neon-high", Some("high")),
        Ok(())
    );
    assert_eq!(
        check(kind, Some(&catalog), "gemini-4-neon-high", Some("xhigh")),
        Verdict::Ok
    );
    assert_eq!(
        check_static(kind, "gemini-4-neon-high", Some("ultra"))
            .unwrap_err()
            .rule,
        Rule::EffortVocabulary
    );
    assert_eq!(
        check_static(kind, "gemini", Some("high")).unwrap_err().rule,
        Rule::Unversioned
    );
    assert_eq!(
        check_static(kind, "gemini-latest", Some("high"))
            .unwrap_err()
            .rule,
        Rule::Unversioned
    );
    let hint = check_static(kind, "gemini-4-neon-high", Some("ultra"))
        .unwrap_err()
        .hint(
            ProviderRef {
                id: Some("agy-main"),
                kind,
            },
            "gemini-4-neon-high",
            Some("ultra"),
        );
    assert!(
        hint.contains(
            "the effort level `ultra` is not one Antigravity accepts: low, medium, high, xhigh, max"
        ),
        "{hint}"
    );
}
