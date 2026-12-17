use super::*;

#[test]
fn scoped_catalog_filter_is_opt_in_for_existing_clients() {
    let items = [CodeSuggestion { label: "main.customers.email".into(), insert_text: "\"email\"".into() }];
    let sql = "SELECT e FROM orders";
    let mut state = CompletionState::for_document();
    state.set_items(&items);
    state.refresh();
    assert!(state.current(sql, "SELECT e".len()).is_some());
    state.restrict_catalog_columns_to_scope();
    assert!(state.current(sql, "SELECT e".len()).is_none());
}

#[test]
fn spans_full_identifier_and_skips_sql_literals_and_comments() {
    let text = "SELECT public.order_history";
    assert_eq!(token_at(text, "SELECT public.ord".len(), false, false, CatalogResolution::Legacy), Some(7..text.len()));
    for text in [
        "SELECT 'ord",
        "SELECT 'isn''t ord",
        "SELECT 'keep \\' ord",
        "SELECT \"ord",
        "SELECT -- ord",
        "SELECT # ord",
        "SELECT [ord",
        "/* outer /* closed */ ord",
        "SELECT $$ord",
        "SELECT $tag$ord",
    ] {
        assert_eq!(token_at(text, text.len(), false, false, CatalogResolution::Legacy), None, "{text}");
    }
    assert_eq!(token_at("-- skip\nord", 11, false, false, CatalogResolution::Legacy), Some(8..11));
    let after_literal = "SELECT $tag$keep$tag$ ord";
    assert_eq!(
        token_at(after_literal, after_literal.len(), false, false, CatalogResolution::Legacy),
        Some(after_literal.len() - "ord".len()..after_literal.len())
    );
    assert_eq!(token_at("select a$b$c ord", 16, false, false, CatalogResolution::Legacy), Some(13..16));
}

#[test]
fn avoids_no_op_and_over_limit_completions() {
    let mut state = CompletionState::default();
    let item = |label: &str, insert_text: &str| CodeSuggestion { label: label.into(), insert_text: insert_text.into() };
    state.set_items(&[item("SELECT", "SELECT"), item("ASC", "ASC")]);
    state.refresh();
    assert!(state.current("select", 6).is_none());
    assert!(state.current("sel", 3).is_some());
    let text = format!("{} as", "x".repeat(UI_TEXT_LEN - 3));
    assert!(state.current(&text, text.len()).is_none());
}

#[test]
fn document_mode_supports_large_utf8_with_exact_caret_and_output_bounds() {
    let items = [
        CodeSuggestion { label: "public.orders.amount".into(), insert_text: "\"amount\"".into() },
        CodeSuggestion { label: "public.orders.amount_due".into(), insert_text: "\"amount_due\"".into() },
    ];
    let mut state = CompletionState::for_document();
    state.set_items(&items);
    state.show();
    let sql = "SELECT o.amnt FROM public.orders AS o;";
    const SLACK: usize = 4;
    let pad = DOCUMENT_LIMIT - sql.len() - SLACK - "/*é*/".len();
    let text = format!("/*é{}*/{sql}", "x".repeat(pad));
    let member = text.find("amnt").unwrap();
    let completion = state.current(&text, member + 2).unwrap();
    assert_eq!(completion.token, member..member + 4);
    assert_eq!(completion.items, [Cow::Borrowed(&items[0])]);
    assert!(state.current(&text, 3).is_none());
    assert!(state.current(&text, text.len() + 1).is_none());
    assert!(state.current(&format!("{text}     "), member + 2).is_none());

    let mut input = CompletionState::default();
    input.set_items(&items);
    input.show();
    assert!(input.current(&text, member + 2).is_none());
}

#[test]
fn document_dialect_completes_quoted_local_columns_without_catalog_items() {
    let keywords = [CodeSuggestion { label: "SELECT".into(), insert_text: "SELECT".into() }];
    for quote in ['"', '`'] {
        let mut state = CompletionState::for_document();
        state.set_items(&keywords);
        state.show();
        let sql = format!("WITH c({quote}Total{quote}) AS (SELECT 1) SELECT c.{quote}To{quote} FROM c");
        let member = sql.rfind(&format!("{quote}To{quote}")).unwrap();
        assert!(state.current(&sql, member + 3).is_none());
        state.set_document_identifier_quote(Some(quote));
        let completion = state.current(&sql, member + 3).unwrap();
        assert_eq!(completion.token, member..member + 4);
        assert_eq!(completion.items[0].insert_text, format!("{quote}Total{quote}"));
    }
}

#[test]
fn function_completions_insert_parentheses_only_when_needed() {
    let mut state = CompletionState::default();
    state.set_items(&[CodeSuggestion { label: "COALESCE(value, fallback)".into(), insert_text: "COALESCE".into() }]);
    state.refresh();
    for (marked, expected) in [
        ("SELECT co|aelxce", "SELECT COALESCE("),
        ("SELECT COALESCE|", "SELECT COALESCE("),
        ("SELECT co|aelxce(1, 2)", "SELECT COALESCE(1, 2)"),
        ("SELECT co|aelxce \t(1, 2)", "SELECT COALESCE \t(1, 2)"),
        ("SELECT 1 FROM orders WHERE COA|", "SELECT 1 FROM orders WHERE COALESCE("),
        ("WITH x AS (SELECT 1) SELECT co|", "WITH x AS (SELECT 1) SELECT COALESCE("),
        ("VALUES (co|)", "VALUES (COALESCE()"),
    ] {
        let caret = marked.find('|').unwrap();
        let mut sql = marked.replace('|', "");
        let completion = state.current(&sql, caret).expect("the function should be offered in an expression");
        assert_eq!(completion.items.len(), 1);
        assert_eq!(completion.items[0].label, "COALESCE(value, fallback)");
        sql.replace_range(completion.token, &completion.items[0].insert_text);
        assert_eq!(sql, expected, "{marked}");
    }
    let text = "select COALESCE(1, 2)";
    assert!(state.current(text, "select COALESCE".len()).is_none(), "an unchanged function with an opening parenthesis is a no-op");
    assert_eq!(state.items()[0].insert_text, "COALESCE", "activation keeps the original wire insertion");
}

#[test]
fn functions_require_an_unqualified_name_prefix_after_the_statement_starts() {
    let mut state = CompletionState::default();
    state.set_items(&[
        CodeSuggestion { label: "SELECT".into(), insert_text: "SELECT".into() },
        CodeSuggestion { label: "FROM".into(), insert_text: "FROM".into() },
        CodeSuggestion { label: "COALESCE(value, fallback)".into(), insert_text: "COALESCE".into() },
        CodeSuggestion { label: "OTHER(scope.coalesce)".into(), insert_text: "OTHER".into() },
    ]);
    state.show();
    for text in [
        "coa",
        "SELECT 1; coa",
        "SELECT ",
        "SELECT * FROM coa",
        "SELECT * FROM users JOIN coa",
        "SELECT * FROM users, coa",
        "SELECT schema.coa",
        "SELECT schema . coa",
        r#"SELECT "schema" . coa"#,
        r#"SELECT o."coa"#,
        "SELECT 'coa",
        "SELECT -- coa",
    ] {
        assert!(
            state.current(text, text.len()).is_none_or(|completion| {
                completion.items.iter().all(|item| !matches!(item.label.as_str(), "COALESCE(value, fallback)" | "OTHER(scope.coalesce)"))
            }),
            "{text}"
        );
    }
    let text = "SELECT coa";
    let completion = state.current(text, text.len()).unwrap();
    assert_eq!(completion.items.len(), 1, "a match must come from the function's bare name");
    assert_eq!(completion.items[0].insert_text, "COALESCE(");
}

#[test]
fn function_signature_and_opening_parenthesis_are_part_of_the_completion_contract() {
    let item = |label: &str, insert_text: &str| CodeSuggestion { label: label.into(), insert_text: insert_text.into() };
    for candidate in [item("COALESCE", "COALESCE"), item("COALESCE(value) note", "COALESCE"), item("COALESCENCE(value)", "COALESCE"), item("F(a)(b)", "F")] {
        assert!(!has_function_signature(&candidate), "{}", candidate.label);
    }
    assert!(has_function_signature(&item("NOW()", "NOW")));
    let mut state = CompletionState::default();
    state.set_items(&[item("COALESCE(value, fallback)", "COALESCE")]);
    state.refresh();
    let text = format!("SELECT {}coa", " ".repeat(UI_TEXT_LEN - "SELECT COALESCE".len()));
    assert!(state.current(&text, text.len()).is_none(), "the extra opening parenthesis must fit the editor budget");
    let text = format!("SELECT {}coa", " ".repeat(UI_TEXT_LEN - "SELECT COALESCE(".len()));
    assert!(state.current(&text, text.len()).is_some());

    // Generic CodeInput suggestions retain their supplied insertion outside recognizable SQL.
    for text in ["replace coa", "let select = coa"] {
        assert_eq!(state.current(text, text.len()).unwrap().items[0].insert_text, "COALESCE");
    }

    state.set_items(&[item("COALESCE", "COALESCE")]);
    let text = "SELECT coa";
    assert_eq!(state.current(text, text.len()).unwrap().items[0].insert_text, "COALESCE");
}

#[test]
fn ranks_quoted_relation_candidates_after_from_and_join_only() {
    let mut state = CompletionState::default();
    let item = |label: &str, insert_text: &str| CodeSuggestion { label: label.into(), insert_text: insert_text.into() };
    state.set_items(&[item("ORDER BY", "ORDER BY"), item("sales.orders", "\"sales\".\"orders\""), item("orders", "`orders`")]);
    state.refresh();
    let labels = |text: &str| state.current(text, text.len()).unwrap().items.into_iter().map(|candidate| candidate.into_owned().label).collect::<Vec<_>>();
    for text in ["SELECT * from ord", "SELECT * FROM t LEFT JoIn ord", "FROM/* comment */ord", "FROM -- comment\n ord"] {
        assert_eq!(labels(text), ["orders", "sales.orders", "ORDER BY"], "{text}");
    }
    for text in ["ord", "SELECT * FROM t WHERE ord", "SELECT 'FROM' ord", "SELECT \"JOIN\" ord", "SELECT schema.from ord", "FROM (ord"] {
        assert_eq!(labels(text), ["ORDER BY", "orders", "sales.orders"], "{text}");
    }
    assert_eq!(labels("SELECT * FROM sales.ord"), ["sales.orders"]);
    assert!(state.current("FROM -- ord", "FROM -- ord".len()).is_none());
    assert!(!quoted_identifier(b"\"name\" + 1"));
    assert!(quoted_identifier(b"\"sales\".\"or\"\"ders\""));
}

#[test]
fn typing_space_only_opens_actual_relations_in_empty_from_and_join_slots() {
    let item = |label: &str, insert_text: &str| CodeSuggestion { label: label.into(), insert_text: insert_text.into() };
    let mut state = CompletionState::default();
    state.set_items(&[
        item("WHERE", "WHERE"),
        item("COUNT(expression)", "COUNT"),
        item("id (column)", "\"id\""),
        item("sales.orders.id", "\"id\""),
        item("sales.orders", "\"sales\".\"orders\""),
        item("line items", "\"line items\""),
    ]);
    state.refresh();
    for marked in ["SELECT * FROM |", "SELECT * FROM t LEFT jOiN |", "SELECT * FROM | WHERE id=1", "SELECT * FROM |;", "SELECT EXISTS (SELECT * FROM |)"] {
        let caret = marked.find('|').unwrap();
        let text = marked.replace('|', "");
        let completion = state.current(&text, caret).unwrap_or_else(|| panic!("missing suggestions at {marked}"));
        assert_eq!(completion.token, caret..caret);
        assert_eq!(completion.items.iter().map(|item| item.label.as_str()).collect::<Vec<_>>(), ["sales.orders", "line items"], "{marked}");
    }
    for marked in [
        "SELECT |",
        "SELECT * FROM  |",
        "SELECT * FROM\n|",
        "SELECT * FROM t WHERE |",
        "SELECT 1 IS DISTINCT FROM |",
        "SELECT t.FROM |",
        "SELECT \"FROM\" |",
        "SELECT 'FROM |' AS text",
        "SELECT * FROM /* JOIN | */ t",
        "SELECT * FROM /* other */ |",
        "SELECT 1 -- JOIN |\n",
        "SELECT * FROM |orders",
        "SELECT * FROM | orders",
        "SELECT * FROM | \"orders\"",
    ] {
        let caret = marked.find('|').unwrap();
        let text = marked.replace('|', "");
        assert!(state.current(&text, caret).is_none(), "{marked}");
    }
}

#[test]
fn document_relation_space_supports_local_ctes_without_a_connection() {
    let mut state = CompletionState::for_document();
    state.set_items(&[CodeSuggestion { label: "SELECT".into(), insert_text: "SELECT".into() }]);
    let text = "WITH recent AS (SELECT 1) SELECT * FROM ";
    let completion = state.current_after_relation_space(text, text.len()).unwrap();
    assert_eq!(completion.token, text.len()..text.len());
    assert_eq!(completion.items[0].insert_text, "recent");
    let text = "SELECT * FROM ";
    assert!(state.current_after_relation_space(text, text.len()).is_none());
    assert!(state.current_after_relation_space("SELECT '🍋'", 9).is_none());
}

#[test]
fn ranks_relations_for_update_and_insert_into_without_treating_expressions_as_write_targets() {
    let item = |label: &str, insert_text: &str| CodeSuggestion { label: label.into(), insert_text: insert_text.into() };
    let mut state = CompletionState::default();
    state.set_items(&[item("ORDER BY", "ORDER BY"), item("public.orders", "\"public\".\"orders\""), item("public.orders.order_code", "\"order_code\"")]);
    state.refresh();
    for sql in ["UPDATE ord", "INSERT INTO ord", "INSERT /* note */ INTO\n ord", "SELECT 1; UPDATE ord"] {
        let completion = state.current(sql, sql.len()).unwrap();
        assert_eq!(completion.items[0].label, "public.orders", "{sql}");
        assert!(!completion.items.iter().any(|item| item.label == "public.orders.order_code"), "{sql}");
    }
    for sql in ["SELECT update ord", "SELECT \"UPDATE\" ord", "SELECT 'UPDATE' ord", "SELECT insert INTO ord"] {
        let completion = state.current(sql, sql.len()).unwrap();
        assert_eq!(completion.items[0].label, "ORDER BY", "{sql}");
    }
    for sql in ["UPDATE \"public\".ord", "INSERT INTO \"public\".ord"] {
        let completion = state.current(sql, sql.len()).unwrap();
        assert_eq!(completion.items[0].insert_text, "\"orders\"", "{sql}");
        assert_eq!(&sql[completion.token], "ord");
    }
}

#[test]
fn update_and_delete_resolve_columns_from_the_target_and_its_alias() {
    let item = |label: &str, insert_text: &str| CodeSuggestion { label: label.into(), insert_text: insert_text.into() };
    let mut state = CompletionState::default();
    state.set_items(&[
        item("archive.old_items.amount_old", "\"amount_old\""),
        item("public.orders.amount", "\"amount\""),
        item("public.orders.order_code", "\"order_code\""),
    ]);
    state.refresh();
    for marked in [
        "UPDATE public.orders SET am|x = 1",
        "UPDATE public.orders SET order_code = 1 WHERE am|x > 1",
        "UPDATE public.orders SET amount = 1 WHERE orders.am|x > 1",
        "UPDATE public.orders AS o SET amount = o.am|x",
        "UPDATE public.orders o SET amount = 2 WHERE o.am|x = 1",
        "DELETE FROM public.orders AS o WHERE o.am|x = 1",
        "SELECT set.am|x FROM public.orders set",
    ] {
        let caret = marked.find('|').unwrap();
        let sql = marked.replace('|', "");
        let completion = state.current(&sql, caret).unwrap();
        assert_eq!(completion.items[0].insert_text, "\"amount\"", "{marked}");
        assert_eq!(&sql[completion.token], "amx", "{marked}");
    }
}

#[test]
fn opens_object_suggestions_at_from_list_commas_in_the_active_query() {
    let item = |label: &str, insert_text: &str| CodeSuggestion { label: label.into(), insert_text: insert_text.into() };
    let mut state = CompletionState::default();
    state.set_items(&[item("ORDER BY", "ORDER BY"), item("public.orders", r#""public"."orders""#)]);
    state.refresh();
    let first = |marked: &str| {
        let caret = marked.find('|').unwrap();
        let sql = marked.replace('|', "");
        state.current(&sql, caret).unwrap().items[0].label.clone()
    };
    for sql in [
        "SELECT * FROM buyers, ord|",
        "SELECT * FROM buyers JOIN invoices ON invoices.id = buyers.id, /* pick relation */ ord|",
        "SELECT * FROM (SELECT * FROM buyers, ord|) q",
        "SELECT EXISTS(SELECT 1 FROM buyers, ord|)",
    ] {
        assert_eq!(first(sql), "public.orders", "{sql}");
    }
    for sql in [
        "SELECT 1, ord| FROM buyers",
        "SELECT COALESCE(buyers.id, ord|) FROM buyers",
        "SELECT EXTRACT(DAY FROM ord|) FROM buyers",
        "SELECT * FROM buyers JOIN invoices ON COALESCE(buyers.id, ord|)",
        "SELECT * FROM buyers WHERE COALESCE(buyers.id, ord|)",
        "SELECT * FROM buyers ORDER BY id, ord|",
        "SELECT * FROM buyers LIMIT 1, ord|",
        "SELECT * FROM buyers; SELECT 1, ord|",
        "SELECT * FROM buyers UNION SELECT 1, ord|",
    ] {
        assert_eq!(first(sql), "ORDER BY", "{sql}");
    }
}

#[test]
fn finds_aliases_for_comma_separated_relations_but_skips_expression_commas() {
    let sql = "SELECT CONCAT(x.first, x.last) FROM buyers x, sales.orders o JOIN receipts r ON r.id = coalesce(o.id, 0) WHERE x.id IN (1, 2)";
    let (tokens, _) = sql_tokens(sql);
    let marked = relation_starters(&tokens).map(|index| tokens[index].text).collect::<Vec<_>>();
    assert_eq!(marked, ["FROM", ",", "JOIN"]);
    let aliases = visible_relations(&tokens).into_iter().map(|relation| relation.alias.unwrap().name).collect::<Vec<_>>();
    assert_eq!(aliases, ["x", "o", "r"]);

    let mut state = CompletionState::default();
    state.set_items(&[
        CodeSuggestion { label: "archive.orders.amount".into(), insert_text: r#""amount""#.into() },
        CodeSuggestion { label: "sales.orders.amount_currency".into(), insert_text: r#""amount_currency""#.into() },
    ]);
    state.refresh();
    let sql = "SELECT o.amunt FROM buyers x, sales.orders o";
    let list = state.current(sql, "SELECT o.am".len()).unwrap();
    assert_eq!(&sql[list.token], "amunt");
    assert_eq!(list.items.iter().map(|item| item.label.as_str()).collect::<Vec<_>>(), ["sales.orders.amount_currency"]);
}

#[test]
fn completes_only_the_member_for_aliases_declared_before_or_after_the_caret() {
    let mut state = CompletionState::default();
    let item = |label: &str, insert_text: &str| CodeSuggestion { label: label.into(), insert_text: insert_text.into() };
    state.set_items(&[
        item("archive.customers.email", "`email`"),
        item("public.orders", "\"public\".\"orders\""),
        item("public.orders.amount", "\"amount\""),
        item("public.orders.amount_currency", "\"amount_currency\""),
        item("public.orders.id", "\"id\""),
    ]);
    state.refresh();
    for marked in [
        "SELECT o.am|ount FROM \"public\".\"orders\" AS o",
        "SELECT 1 FROM public.orders o WHERE o.am|ount > 0",
        "SELECT \"o\".am|ount FROM public.orders AS \"o\"",
    ] {
        let caret = marked.find('|').unwrap();
        let sql = marked.replace('|', "");
        let list = state.current(&sql, caret).unwrap();
        assert_eq!(&sql[list.token], "amount");
        assert_eq!(list.items[0].insert_text, "\"amount\"");
        assert_eq!(list.items[1].insert_text, "\"amount_currency\"");
    }
    let marked = "SELECT c.| FROM public.orders o JOIN `archive`.`customers` c ON c.id = o.id";
    let caret = marked.find('|').unwrap();
    let sql = marked.replace('|', "");
    let list = state.current(&sql, caret).unwrap();
    assert_eq!(list.token, caret..caret);
    assert_eq!(list.items.iter().map(|item| item.insert_text.as_str()).collect::<Vec<_>>(), ["`email`"]);
    assert!(state.current("SELECT o.am; SELECT * FROM public.orders o", "SELECT o.am".len()).is_none());
    assert!(state.current("SELECT archive.c", "SELECT archive.c".len()).is_none());
}

#[test]
fn completes_quoted_members_with_exact_suffix_and_escapes() {
    let item = |label: &str, insert_text: &str| CodeSuggestion { label: label.into(), insert_text: insert_text.into() };
    let mut state = CompletionState::default();
    state.set_items(&[
        item("public.orders", r#""public"."orders""#),
        item("public.orders.Total Amount", r#""Total Amount""#),
        item("public.orders.Amount \"Paid\"", r#""Amount ""Paid""""#),
        item("archive.other.Total Archive", r#""Total Archive""#),
    ]);
    state.show();
    let replacement = |state: &CompletionState, marked: &str| {
        let caret = marked.find('|').unwrap();
        let mut sql = marked.replace('|', "");
        let completion = state.current(&sql, caret)?;
        assert_eq!(completion.items.len(), 1, "{marked}");
        let insertion = completion.items[0].insert_text.clone();
        sql.replace_range(completion.token, &insertion);
        Some(sql)
    };
    for (marked, expected) in [
        (r#"SELECT "o"."Total A|mnt" FROM public.orders AS "o""#, r#"SELECT "o"."Total Amount" FROM public.orders AS "o""#),
        (r#"SELECT 1 FROM public.orders o WHERE o."Total A|"#, r#"SELECT 1 FROM public.orders o WHERE o."Total Amount""#),
        (r#"SELECT o."Amount ""Pa|yd""" FROM public.orders o"#, r#"SELECT o."Amount ""Paid""" FROM public.orders o"#),
        (r#"SELECT d."al|x" FROM (SELECT 1 AS Alpha) d"#, r#"SELECT d."alpha" FROM (SELECT 1 AS Alpha) d"#),
    ] {
        assert_eq!(replacement(&state, marked).as_deref(), Some(expected), "{marked}");
    }
    for marked in [
        r#"SELECT o."Amount "|"Pa" FROM public.orders o"#,
        r#"SELECT o."Total A| FROM "public"."orders" o"#,
        "SELECT o.`Total A|mnt` FROM public.orders o",
        "SELECT o.'Total A|mnt' FROM public.orders o",
        r#"SELECT 'o."Total A|mnt"' FROM public.orders o"#,
        r#"SELECT 1 /* o."Total A|mnt" */ FROM public.orders o"#,
        r#"SELECT $$o."Total A|mnt"$$ FROM public.orders o"#,
        r#"SELECT * FROM orders."Total A|mnt""#,
    ] {
        assert_eq!(replacement(&state, marked), None, "{marked}");
    }

    state.set_items(&[item("public.orders", "`public`.`orders`"), item("public.orders.Total Amount", "`Total Amount`")]);
    assert_eq!(
        replacement(&state, "SELECT `o`.`Total A|mnt` FROM public.orders AS `o`").as_deref(),
        Some("SELECT `o`.`Total Amount` FROM public.orders AS `o`")
    );
    assert_eq!(replacement(&state, r#"SELECT o."Total A|mnt" FROM public.orders o"#), None);
}

#[test]
fn quoted_members_respect_popup_and_editor_limits() {
    let items = (0..MAX_VISIBLE + 2)
        .map(|index| CodeSuggestion { label: format!("public.orders.Total{index}"), insert_text: format!(r#""Total{index}""#) })
        .collect::<Vec<_>>();
    let mut state = CompletionState::default();
    state.set_items(&items);
    state.show();
    let sql = r#"SELECT o."T" FROM public.orders o"#;
    let caret = sql.find("\"T").unwrap() + 2;
    assert_eq!(state.current(sql, caret).unwrap().items.len(), MAX_VISIBLE);
    let padding = format!("/*{}*/", "x".repeat(UI_TEXT_LEN - sql.len() - 4));
    let full = format!("{padding}{sql}");
    assert!(state.current(&full, padding.len() + caret).is_none());
}

#[test]
fn qualified_completion_resolves_quoted_base_aliases_and_catalog_paths() {
    let item = |label: &str, insert_text: &str| CodeSuggestion { label: label.into(), insert_text: insert_text.into() };
    let mut state = CompletionState::default();
    state.set_items(&[
        item("public.Orders.regional_total", r#""regional_total""#),
        item("public.orders.global_total", r#""global_total""#),
        item("sales.orders", r#""sales"."orders""#),
    ]);
    state.refresh();
    let list = |marked: &str| {
        let caret = marked.find('|').unwrap();
        let sql = marked.replace('|', "");
        state.current(&sql, caret).map(|completion| {
            assert_eq!(completion.token, caret..caret);
            completion.items.into_iter().map(|item| item.insert_text.clone()).collect::<Vec<_>>()
        })
    };
    let from = r#" FROM public."Orders" AS "Report" JOIN public."orders" AS "report" ON true"#;
    assert_eq!(list(&format!(r#"SELECT "Report".|{from}"#)).unwrap(), [r#""regional_total""#]);
    assert_eq!(list(&format!(r#"SELECT "report".|{from}"#)).unwrap(), [r#""global_total""#]);
    assert_eq!(list(&format!("SELECT REPORT.|{from}")).unwrap(), [r#""global_total""#]);
    assert!(list(&format!(r#"SELECT "REPORT".|{from}"#)).is_none());
    assert_eq!(list(r#"SELECT public."Orders".|"#).unwrap(), [r#""regional_total""#]);
    assert_eq!(list(r#"SELECT orders.| FROM public."orders""#).unwrap(), [r#""global_total""#]);
    assert!(list(r#"SELECT public.orders.|"#).is_none());
    let sql = "SELECT sales.or FROM unavailable_table AS sales";
    assert!(state.current(sql, "SELECT sales.or".len()).is_none());
    let sql = "SELECT * FROM sales.or";
    assert_eq!(state.current(sql, sql.len()).unwrap().items[0].label, "sales.orders");
}

#[test]
fn qualified_completion_resolves_ctes_and_derived_aliases_by_quoted_spelling() {
    let mut state = CompletionState::default();
    state.set_items(&[CodeSuggestion { label: "SELECT".into(), insert_text: "SELECT".into() }]);
    state.refresh();
    let list = |marked: &str| {
        let caret = marked.find('|').unwrap();
        let sql = marked.replace('|', "");
        state.current(&sql, caret).map(|completion| completion.items.into_iter().map(|item| item.insert_text.clone()).collect::<Vec<_>>())
    };
    let ctes = r#"WITH "Sales" AS (SELECT 1 AS regional), "sales" AS (SELECT 2 AS global)"#;
    assert_eq!(list(&format!(r#"{ctes} SELECT q.| FROM "Sales" AS q"#)).unwrap(), ["regional"]);
    assert_eq!(list(&format!(r#"{ctes} SELECT q.| FROM "sales" AS q"#)).unwrap(), ["global"]);
    assert!(list(&format!(r#"{ctes} SELECT q.| FROM "SALES" AS q"#)).is_none());
    let derived = r#" FROM (SELECT 1 AS regional) "q""Alias" JOIN (SELECT 2 AS global) "q""alias" ON true"#;
    assert_eq!(list(&format!(r#"SELECT "q""Alias".|{derived}"#)).unwrap(), ["regional"]);
    assert_eq!(list(&format!(r#"SELECT "q""alias".|{derived}"#)).unwrap(), ["global"]);
    assert!(list(&format!(r#"SELECT "Q""ALIAS".|{derived}"#)).is_none());
    assert_eq!(list("SELECT result.| FROM (SELECT 1 AS sample) [Result]").unwrap(), ["sample"]);
}

#[test]
fn ranks_known_relation_columns_and_keeps_qualified_tables_in_from() {
    let mut state = CompletionState::default();
    let item = |label: &str, insert_text: &str| CodeSuggestion { label: label.into(), insert_text: insert_text.into() };
    state.set_items(&[
        item("other.sales.amount", "\"amount\""),
        item("amount", "\"amount\""),
        item("public.orders.amount", "\"amount\""),
        item("public.orders", "\"public\".\"orders\""),
        item("public.orders.ordering", "\"ordering\""),
        item("ORDER BY", "ORDER BY"),
    ]);
    state.refresh();
    let list = state.current("SELECT am FROM public.orders o", "SELECT am".len()).unwrap();
    assert_eq!(list.items.iter().map(|item| item.label.as_str()).collect::<Vec<_>>(), ["public.orders.amount"]);
    let sql = "SELECT * FROM public.or";
    let list = state.current(sql, sql.len()).unwrap();
    assert_eq!(&sql[list.token], "public.or");
    assert_eq!(list.items.iter().map(|item| item.label.as_str()).collect::<Vec<_>>(), ["public.orders"]);
    let sql = "SELECT payload #>> '{key}' FROM public.or";
    assert!(state.current(sql, sql.len()).is_some());
}

#[test]
fn join_completions_qualify_duplicate_members_without_replacing_unique_insertions() {
    let mut state = CompletionState::default();
    let item = |label: &str, insert_text: &str| CodeSuggestion { label: label.into(), insert_text: insert_text.into() };
    state.set_items(&[
        item("id", r#""id""#),
        item("public.orders.id", r#""id""#),
        item("public.customers.id", r#""id""#),
        item("public.orders.identifier", r#""identifier""#),
        item("public.orders.Code", r#""Code""#),
        item("public.customers.code", r#""code""#),
    ]);
    state.refresh();
    let list = |marked: &str| {
        let caret = marked.find('|').unwrap();
        let sql = marked.replace('|', "");
        state.current(&sql, caret).map_or_else(Vec::new, |result| {
            assert!(result.token.contains(&caret) || result.token.end == caret);
            result.items.into_iter().map(|item| item.into_owned().insert_text).collect::<Vec<_>>()
        })
    };
    assert_eq!(
        list(r#"SELECT i|d_old FROM public.orders AS o JOIN public.customers AS "C""name" ON true"#),
        [r#"o."id""#, r#""C""name"."id""#, r#""identifier""#],
    );
    assert_eq!(list("SELECT i|d FROM public.orders o JOIN public.orders p ON true"), [r#"o."id""#, r#"p."id""#, r#"o."identifier""#, r#"p."identifier""#],);
    assert!(list("SELECT id| FROM public.orders o JOIN public.customers o ON true").iter().all(|item| item == r#""identifier""#));
    assert_eq!(list("SELECT co| FROM public.orders o JOIN public.customers c ON true"), [r#""Code""#, r#""code""#]);
    for statement in [
        "SELECT 1 AS id| FROM public.orders o JOIN public.customers c ON true",
        "SELECT * FROM public.orders i|d_old JOIN public.customers c ON true",
        "SELECT * FROM public.orders o JOIN public.customers AS i|d_old ON true",
    ] {
        assert!(list(statement).iter().all(|item| !item.contains('.')), "{statement}");
    }
    assert!(list("SELECT * FROM public.orders o JOIN public.customers c ON true WHERE id| > 1").contains(&r#"o."id""#.to_owned()));
    assert!(!list("SELECT * FROM public.orders o JOIN public.customers c ON id| = 1 JOIN public.orders p ON true").iter().any(|item| item.starts_with("p.")));
    for statement in [
        "SELECT id| FROM public.orders o FULL JOIN public.customers c USING (id)",
        "SELECT * FROM public.orders o JOIN public.customers c USING (id|)",
        "SELECT id| FROM public.orders o NATURAL JOIN public.customers c",
    ] {
        assert!(list(statement).contains(&r#""id""#.to_owned()), "{statement}");
    }
}

#[test]
fn join_completions_resolve_local_projections_and_skip_invalid_repeated_members() {
    let mut state = CompletionState::default();
    state.set_items(&[
        CodeSuggestion { label: "sales.orders.id".into(), insert_text: "`id`".into() },
        CodeSuggestion { label: "id".into(), insert_text: "`id`".into() },
    ]);
    state.refresh();
    let list = |marked: &str| {
        let caret = marked.find('|').unwrap();
        let sql = marked.replace('|', "");
        state.current(&sql, caret).map_or_else(Vec::new, |result| result.items.into_iter().map(|item| item.into_owned().insert_text).collect())
    };
    assert_eq!(
        list("WITH local AS (SELECT 1 AS id) SELECT id| FROM sales.orders AS `O` JOIN local AS c ON true JOIN (SELECT 2 AS id) AS d ON true"),
        ["`O`.`id`", "c.id", "d.id"],
    );
    assert_eq!(list("SELECT id| FROM sales.orders o JOIN (SELECT 1 AS id, 2 AS id) d ON true"), ["o.`id`"]);
    assert!(list("SELECT id| FROM (SELECT 1 AS id, 2 AS id) d").is_empty());
}

#[test]
fn correlated_subqueries_complete_the_nearest_outer_binding() {
    let mut state = CompletionState::default();
    state.use_postgres_catalog_resolution();
    state.set_items(&[
        CodeSuggestion { label: "sales.orders".into(), insert_text: r#""sales"."orders""#.into() },
        CodeSuggestion { label: "sales.orders.order_id".into(), insert_text: r#""order_id""#.into() },
        CodeSuggestion { label: "sales.orders.Order.Key".into(), insert_text: r#""Order.Key""#.into() },
        CodeSuggestion { label: "sales.items".into(), insert_text: r#""sales"."items""#.into() },
        CodeSuggestion { label: "sales.items.item_id".into(), insert_text: r#""item_id""#.into() },
    ]);
    state.refresh();
    let replace = |marked: &str| {
        let caret = marked.find('|').unwrap();
        let text = marked.replace('|', "");
        state
            .current_with_mode(&text, caret, true)
            .map(|completion| {
                completion
                    .items
                    .iter()
                    .map(|item| {
                        let mut text = text.clone();
                        text.replace_range(completion.token.clone(), &item.insert_text);
                        text
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };

    for (marked, expected) in [
        (
            r#"SELECT o.order_id FROM sales.orders o WHERE EXISTS (SELECT 1 FROM sales.items i WHERE i.item_id = o.order_|tail)"#,
            r#"SELECT o.order_id FROM sales.orders o WHERE EXISTS (SELECT 1 FROM sales.items i WHERE i.item_id = o."order_id")"#,
        ),
        (
            r#"SELECT (SELECT "O"."Order.K|tail" FROM sales.items i) FROM sales.orders AS "O""#,
            r#"SELECT (SELECT "O"."Order.Key" FROM sales.items i) FROM sales.orders AS "O""#,
        ),
        (
            r#"SELECT (SELECT (SELECT o.ite|) FROM sales.items o) FROM sales.orders o"#,
            r#"SELECT (SELECT (SELECT o."item_id") FROM sales.items o) FROM sales.orders o"#,
        ),
        (
            "WITH data AS (SELECT 1 AS outer_key) SELECT (WITH data AS (SELECT 2 AS wrong) SELECT d.outer_|) FROM data d",
            "WITH data AS (SELECT 1 AS outer_key) SELECT (WITH data AS (SELECT 2 AS wrong) SELECT d.outer_key) FROM data d",
        ),
        ("SELECT (SELECT d.exa|) FROM (SELECT 1 AS exact_name) d", "SELECT (SELECT d.exact_name) FROM (SELECT 1 AS exact_name) d"),
    ] {
        assert_eq!(replace(marked), [expected], "{marked}");
    }

    for marked in [
        "SELECT (SELECT o.orde| FROM sales.items o) FROM sales.orders o",
        r#"SELECT (SELECT o.orde|) FROM sales.orders "O""#,
        "WITH derived AS (SELECT o.orde| FROM sales.items i) SELECT * FROM sales.orders o",
        "SELECT * FROM sales.orders o JOIN (SELECT o.orde| FROM sales.items i) d ON true",
        "SELECT * FROM sales.orders o JOIN (SELECT (SELECT o.orde|) FROM sales.items i) d ON true",
        "SELECT * FROM sales.orders o UNION ALL SELECT (SELECT o.orde|) FROM sales.items i",
        "SELECT (SELECT o.orde| FROM sales.items i), (SELECT 1 FROM sales.orders o)",
        "SELECT * FROM sales.items i JOIN sales.items j ON EXISTS (SELECT o.orde|) JOIN sales.orders o ON true",
    ] {
        assert!(replace(marked).is_empty(), "an unavailable outer qualifier must not complete: {marked}");
    }
}

#[test]
fn correlated_mysql_members_use_backtick_ranges() {
    let mut state = CompletionState::default();
    state.use_mysql_catalog_resolution();
    state.set_items(&[
        CodeSuggestion { label: "shop.orders".into(), insert_text: "`shop`.`orders`".into() },
        CodeSuggestion { label: "shop.orders.Amount`Paid".into(), insert_text: "`Amount``Paid`".into() },
    ]);
    state.refresh();
    let marked = "SELECT * FROM shop.orders `Outer` WHERE 1 IN (SELECT `Outer`.`amount``p|suffix`)";
    let caret = marked.find('|').unwrap();
    let mut sql = marked.replace('|', "");
    let completion = state.current_with_mode(&sql, caret, true).unwrap();
    assert_eq!(completion.items.len(), 1);
    let insertion = completion.items[0].insert_text.clone();
    sql.replace_range(completion.token, &insertion);
    assert_eq!(sql, "SELECT * FROM shop.orders `Outer` WHERE 1 IN (SELECT `Outer`.`Amount``Paid`)");
}

#[test]
fn completes_only_the_table_after_a_quoted_schema_in_from_and_join() {
    let item = |label: &str, insert_text: &str| CodeSuggestion { label: label.into(), insert_text: insert_text.into() };
    let mut state = CompletionState::default();
    state.set_items(&[
        item("sales.orders", r#""sales"."orders""#),
        item("Sales.Orders", r#""Sales"."Orders""#),
        item(r#"north."region".or"ders"#, r#""north.""region"""."or""ders""#),
        item("mysql.archive.orders", "`mysql.archive`.`orders`"),
        item("Sales.Orders.order_count", r#""order_count""#),
        item("ORDER BY", "ORDER BY"),
    ]);
    state.refresh();
    for (marked, expected) in [
        (r#"SELECT * FROM "Sales".or|dold AS o"#, r#"SELECT * FROM "Sales"."Orders" AS o"#),
        (r#"SELECT * FROM "sales".or|dold AS o"#, r#"SELECT * FROM "sales"."orders" AS o"#),
        (r#"SELECT * FROM buyers, "Sales".or|dold AS o"#, r#"SELECT * FROM buyers, "Sales"."Orders" AS o"#),
        (
            r#"JOIN /* previous join condition */ "north.""region""".or|d ON true"#,
            r#"JOIN /* previous join condition */ "north.""region"""."or""ders" ON true"#,
        ),
        ("SELECT * FROM other JOIN `mysql.archive`.or|dold AS o ON true", "SELECT * FROM other JOIN `mysql.archive`.`orders` AS o ON true"),
        (r#"SELECT * FROM "Sales".|"#, r#"SELECT * FROM "Sales"."Orders""#),
    ] {
        let caret = marked.find('|').unwrap();
        let mut sql = marked.replace('|', "");
        let completion = state.current(&sql, caret).unwrap();
        assert_eq!(completion.items.len(), 1, "{marked}");
        let insertion = completion.items[0].insert_text.clone();
        sql.replace_range(completion.token, &insertion);
        assert_eq!(sql, expected);
    }
    for sql in [r#"SELECT * FROM "SALES".or"#, r#"SELECT "Sales".or"#, r#"SELECT 1 IS DISTINCT FROM "Sales".or"#] {
        assert!(state.current(sql, sql.len()).is_none(), "{sql}");
    }
}

#[test]
fn explicit_completion_accepts_empty_prefix_but_skips_literals_and_comments() {
    let mut state = CompletionState::default();
    state.set_items(&[
        CodeSuggestion { label: "SELECT".into(), insert_text: "SELECT".into() },
        CodeSuggestion { label: "public.orders".into(), insert_text: "\"public\".\"orders\"".into() },
    ]);
    state.refresh();
    assert!(state.current("SELECT ", "SELECT ".len()).is_none());
    state.show();
    let text = "SELECT * FROM ";
    let list = state.current(text, text.len()).unwrap();
    assert_eq!(list.token, text.len()..text.len());
    assert_eq!(list.items[0].label, "public.orders");
    for text in ["SELECT '", "SELECT -- ", "SELECT /* ", "SELECT $$"] {
        assert!(state.current(text, text.len()).is_none(), "{text:?}");
    }
}

#[test]
fn wildcard_catalog_lookup_disambiguates_equal_table_names() {
    let item = |label: &str, insert_text: &str| CodeSuggestion { label: label.into(), insert_text: insert_text.into() };
    let mut state = CompletionState::default();
    state.set_items(&[
        item("archive.orders", r#""archive"."orders""#),
        item("public.orders.amount", r#""amount""#),
        item("public.orders.total", r#""total""#),
        item("local_orders.id", r#""id""#),
        item("label.local_orders", r#""label.local_orders""#),
    ]);
    let part = |name: &str, insertion: &str| LocalColumn { name: name.into(), insertion: insertion.into() };
    assert!(state.catalog_columns(&[part("orders", "orders")]).is_empty());
    let columns = state.catalog_columns(&[part("public", "public"), part("orders", "orders")]);
    assert_eq!(columns.iter().map(|column| column.name.as_str()).collect::<Vec<_>>(), ["amount", "total"]);
    assert!(state.catalog_columns(&[part("public", "public"), part("Orders", r#""Orders""#)]).is_empty());
    assert_eq!(state.catalog_columns(&[part("local_orders", "local_orders")])[0].name, "id");
}

#[test]
fn preferred_catalog_relations_use_canonical_case_and_exact_paths() {
    let item = |label: &str, insert_text: &str| CodeSuggestion { label: label.into(), insert_text: insert_text.into() };
    let mut state = CompletionState::default();
    state.set_items(&[
        item("orders", r#""Sales"."orders""#),
        item("orders", r#""Sales"."orders""#),
        item("Orders", r#""archive"."Orders""#),
        item("Sales.orders.current_id", r#""current_id""#),
        item("archive.Orders.mixed_id", r#""mixed_id""#),
        item("public.orders.legacy_id", r#""legacy_id""#),
    ]);
    let part = |name: &str, insertion: &str| LocalColumn { name: name.into(), insertion: insertion.into() };
    for (table, insertion, expected) in [("ORDERS", "ORDERS", "current_id"), ("orders", r#""orders""#, "current_id"), ("Orders", r#""Orders""#, "mixed_id")] {
        assert_eq!(state.catalog_columns(&[part(table, insertion)])[0].name, expected);
    }
    assert!(!state.catalog.contains_key("orders"));
    assert!(!state.catalog.contains_key("Orders"));
    assert_eq!(state.catalog_columns(&[part("public", "public"), part("orders", "orders")])[0].name, "legacy_id");

    state.set_items(&[item("orders", r#""Sales"."orders""#), item("public.orders.legacy_id", r#""legacy_id""#)]);
    assert!(state.catalog_indices(&[part("orders", "orders")]).unwrap_or_default().unwrap().is_empty());
    state.set_items(&[item("orders", r#""Sales"."orders""#), item("orders", r#""public"."orders""#), item("public.orders.legacy_id", r#""legacy_id""#)]);
    assert!(state.catalog_indices(&[part("orders", "orders")]).is_err());
    assert_eq!(state.catalog_columns(&[part("public", "public"), part("orders", "orders")])[0].name, "legacy_id");
}

#[test]
fn preferred_catalog_columns_respect_explicit_joins_and_cte_shadowing() {
    let item = |label: &str, insert_text: &str| CodeSuggestion { label: label.into(), insert_text: insert_text.into() };
    let mut state = CompletionState::default();
    state.set_items(&[
        item("orders", r#""sales"."orders""#),
        item("archive.orders.total_archive", r#""total_archive""#),
        item("sales.orders.total_current", r#""total_current""#),
    ]);
    state.refresh();
    let completions = |marked: &str| {
        let caret = marked.find('|').unwrap();
        let sql = marked.replace('|', "");
        state.current(&sql, caret).unwrap().items.iter().map(|item| item.insert_text.clone()).collect::<Vec<_>>()
    };
    assert_eq!(completions("SELECT to| FROM orders o"), [r#""total_current""#]);
    assert_eq!(completions("SELECT o.to| FROM orders o JOIN archive.orders a ON true"), [r#""total_current""#]);
    assert_eq!(completions("SELECT a.to| FROM orders o JOIN archive.orders a ON true"), [r#""total_archive""#]);
    assert_eq!(completions("SELECT to| FROM orders o JOIN archive.orders a ON true"), [r#""total_archive""#, r#""total_current""#]);
    assert_eq!(completions("WITH orders AS (SELECT 1 AS total_cte) SELECT o.to| FROM orders o"), ["total_cte"]);
    assert_eq!(completions("WITH orders AS (SELECT 1 AS total_cte) SELECT to| FROM orders"), ["total_cte"]);
}
