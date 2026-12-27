//! One fixture per editing rule: a file as a project may hold it, an edit, and the exact text the
//! file becomes.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{Edit, ModuleAt, Staged, Table};

/// A directory of its own, removed when dropped.
struct Project(PathBuf);

impl Project {
    fn new(files: &[(&str, &str)]) -> Project {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("ulo-cli-editor-{}-{number}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("a scratch directory");
        for (file, text) in files {
            let path = root.join(file);
            fs::create_dir_all(path.parent().expect("a parent")).expect("a directory");
            fs::write(path, text).expect("a file");
        }
        Project(root)
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.0.join(file)).expect(file)
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// `source`, as `file`, after `edits`.
fn after(file: &str, source: &str, edits: &[Edit]) -> String {
    let project = Project::new(&[(file, source)]);
    let mut staged = Staged::new(&project.0);
    staged.stage(edits).unwrap_or_else(|refusal| panic!("{refusal}\n{source}"));
    staged.commit().expect("written");
    project.read(file)
}

/// Why `edit` is refused on `source`, as `file`.
fn refused(file: &str, source: &str, edit: Edit) -> String {
    let project = Project::new(&[(file, source)]);
    let refusal = Staged::new(&project.0).stage(&[edit]).expect_err(source);
    refusal.reasons.iter().map(|(_, reason)| reason.clone()).collect::<Vec<_>>().join("; ")
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

/// The text of a `main` whose body is `body`.
fn main_rs(body: &str) -> String {
    format!("fn main() {{\n{body}\n}}\n")
}

mod server {
    use super::*;

    const NEW: &str = "b::Server::new(2)";

    fn server(before: &[&str]) -> Edit {
        Edit::Server { file: "src/main.rs".into(), expr: NEW.into(), before: strings(before) }
    }

    #[track_caller]
    fn check(source: &str, before: &[&str], expected: &str) {
        assert_eq!(after("src/main.rs", &main_rs(source), &[server(before)]), main_rs(expected));
    }

    #[test]
    fn one_server_on_a_line_of_its_own_becomes_a_tuple_a_line_each() {
        check(
            "    ulo_runtime_tokio::run(\n        AppModule,\n        a::Server::new(1),\n    )?;",
            &[],
            "    ulo_runtime_tokio::run(\n        AppModule,\n        (\n            a::Server::new(1),\n            b::Server::new(2),\n        ),\n    )?;",
        );
    }

    #[test]
    fn a_server_earlier_in_the_catalog_goes_first_in_the_new_tuple() {
        check(
            "    ulo_runtime_tokio::run(\n        AppModule,\n        c::Server::new(3),\n    )?;",
            &["c::Server::new("],
            "    ulo_runtime_tokio::run(\n        AppModule,\n        (\n            b::Server::new(2),\n            c::Server::new(3),\n        ),\n    )?;",
        );
    }

    #[test]
    fn one_server_in_line_is_wrapped_in_line() {
        check(
            "    ulo_runtime_tokio::run(AppModule, a::Server::new(1));",
            &[],
            "    ulo_runtime_tokio::run(AppModule, (a::Server::new(1), b::Server::new(2)));",
        );
    }

    #[test]
    fn a_tuple_gains_a_line() {
        check(
            "    ulo_runtime_tokio::run(\n        AppModule,\n        (\n            a::Server::new(1),\n            c::Server::new(3)\n        ),\n    )?;",
            &[],
            "    ulo_runtime_tokio::run(\n        AppModule,\n        (\n            a::Server::new(1),\n            c::Server::new(3),\n            b::Server::new(2),\n        ),\n    )?;",
        );
    }

    #[test]
    fn a_tuple_takes_the_server_before_a_later_one() {
        check(
            "    ulo_runtime_tokio::run(\n        AppModule,\n        (\n            a::Server::new(1),\n            // the last one\n            c::Server::new(3),\n        ),\n    )?;",
            &["c::Server::new("],
            "    ulo_runtime_tokio::run(\n        AppModule,\n        (\n            a::Server::new(1),\n            b::Server::new(2),\n            // the last one\n            c::Server::new(3),\n        ),\n    )?;",
        );
    }

    #[test]
    fn the_empty_slot_after_a_trailing_comma_is_filled() {
        check("    ulo_runtime_tokio::run(M, (a,));", &[], "    ulo_runtime_tokio::run(M, (a, b::Server::new(2)));");
        check("    ulo_runtime_tokio::run(M, (a, c,));", &[], "    ulo_runtime_tokio::run(M, (a, c, b::Server::new(2)));");
        check("    ulo_runtime_tokio::run(M, (a, c));", &["c"], "    ulo_runtime_tokio::run(M, (a, b::Server::new(2), c));");
    }

    #[test]
    fn a_ninth_server_is_refused() {
        let source = main_rs("    ulo_runtime_tokio::run(M, (a, b, c, d, e, f, g, h));");
        assert!(refused("src/main.rs", &source, server(&[])).contains("8 servers"));
    }

    #[test]
    fn servers_held_in_a_variable_are_refused() {
        let source = main_rs("    ulo_runtime_tokio::run(M, servers);");
        assert!(refused("src/main.rs", &source, server(&[])).contains("may already be a tuple"));
    }

    #[test]
    fn servers_returned_by_a_function_are_refused() {
        for call in ["servers()", "app::servers()", "servers.clone()"] {
            let source = main_rs(&format!("    ulo_runtime_tokio::run(M, {call});"));
            assert!(refused("src/main.rs", &source, server(&[])).contains("may already be a tuple"), "{call}");
        }
    }

    #[test]
    fn a_listen_chain_gains_a_bind() {
        check("    app.bind(a).listen();", &[], "    app.bind(a).bind(b::Server::new(2)).listen();");
        check(
            "    app\n        .bind(a)\n        .listen()\n        .await?;",
            &[],
            "    app\n        .bind(a)\n        .bind(b::Server::new(2))\n        .listen()\n        .await?;",
        );
        check(
            "    app\n        .bind(a)\n        .bind(c)\n        .listen();",
            &["c"],
            "    app\n        .bind(a)\n        .bind(b::Server::new(2))\n        .bind(c)\n        .listen();",
        );
    }

    #[test]
    fn a_server_already_there_changes_nothing() {
        for source in [
            "    ulo_runtime_tokio::run(M, b::Server::new(2).knob(1));",
            "    ulo_runtime_tokio::run(M, (a, b::Server::new(2)));",
            "    app.bind(b::Server::new(2)).listen();",
        ] {
            check(source, &[], source);
        }
    }

    #[test]
    fn no_site_and_two_sites_are_refused() {
        let none = main_rs("    serve();");
        assert!(refused("src/main.rs", &none, server(&[])).starts_with("no `ulo_runtime_tokio::run(..)`"));
        let two = main_rs("    ulo_runtime_tokio::run(M, a);\n    app.listen();");
        assert!(refused("src/main.rs", &two, server(&[])).starts_with("2 places"));
    }

    #[test]
    fn a_call_in_a_test_module_is_not_a_site() {
        let source = "fn main() {\n    ulo_runtime_tokio::run(M, a::Server::new(1));\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        app.listen();\n    }\n}\n";
        let edited = after("src/main.rs", source, &[server(&[])]);
        assert_eq!(edited, source.replace("(M, a::Server::new(1))", "(M, (a::Server::new(1), b::Server::new(2)))"));
    }
}

mod root {
    use super::*;

    const APP: &str = "pub struct AppModule;\n\nimpl Module for AppModule {\n    fn register(&self, m: &mut ModuleDef<'_>) {\n        m.import(A);\n    }\n}\n\nstruct Other;\n\nimpl Module for Other {\n    fn register(&self, m: &mut ModuleDef<'_>) {}\n}\n";

    fn import() -> Edit {
        Edit::Register {
            module: ModuleAt::Root { main: "src/main.rs".into() },
            statement: "m.import(B);".into(),
            before: Vec::new(),
        }
    }

    #[test]
    fn the_type_main_runs_is_followed_to_its_file() {
        for main in [
            "use app::AppModule;\nmod app;\nfn main() {\n    ulo_runtime_tokio::run(AppModule::new(config), s);\n}\n",
            "use crate::app::{AppModule, Other};\nfn main() {\n    App::builder(AppModule).wire();\n}\n",
            "mod app;\nfn main() {\n    ulo::App::builder(app::AppModule { x }).wire();\n}\n",
        ] {
            let project = Project::new(&[("src/main.rs", main), ("src/app.rs", APP)]);
            let mut staged = Staged::new(&project.0);
            staged.stage(&[import()]).unwrap_or_else(|refusal| panic!("{refusal}\n{main}"));
            staged.commit().expect("written");
            assert_eq!(project.read("src/app.rs"), APP.replace("m.import(A);\n", "m.import(A);\n        m.import(B);\n"), "{main}");
        }
    }

    #[test]
    fn a_root_in_main_or_in_a_module_directory_is_found() {
        let main = format!("{APP}fn main() {{\n    ulo_runtime_tokio::run(AppModule, s);\n}}\n");
        let edited = after("src/main.rs", &main, &[import()]);
        assert!(edited.contains("m.import(A);\n        m.import(B);\n"), "{edited}");

        let project = Project::new(&[
            ("src/main.rs", "use app::AppModule;\nfn main() {\n    ulo_runtime_tokio::run(AppModule, s);\n}\n"),
            ("src/app/mod.rs", APP),
        ]);
        let mut staged = Staged::new(&project.0);
        let changes = staged.stage(&[import()]).expect("staged");
        assert_eq!(changes[0].file, "src/app/mod.rs");
    }

    #[test]
    fn a_root_held_in_a_variable_is_refused() {
        let main = main_rs("    let root = AppModule;\n    ulo_runtime_tokio::run(root, s);");
        assert!(refused("src/main.rs", &main, import()).contains("`root`"));
    }
}

mod register {
    use super::*;

    fn at(name: &str) -> ModuleAt {
        ModuleAt::Named { file: "src/m.rs".into(), name: name.into() }
    }

    fn register(statement: &str, before: &[&str]) -> Edit {
        Edit::Register { module: at("M"), statement: statement.into(), before: strings(before) }
    }

    fn module(body: &str) -> String {
        format!("impl Module for M {{\n    fn register(&self, m: &mut ModuleDef<'_>) {body}\n}}\n")
    }

    #[track_caller]
    fn check(body: &str, statement: &str, before: &[&str], expected: &str) {
        assert_eq!(after("src/m.rs", &module(body), &[register(statement, before)]), module(expected));
    }

    #[test]
    fn a_statement_goes_at_the_end_of_register() {
        check("{\n        m.global();\n    }", "m.import(B);", &[], "{\n        m.global();\n        m.import(B);\n    }");
    }

    #[test]
    fn a_statement_of_several_lines_keeps_its_shape() {
        check(
            "{\n        m.global();\n    }",
            "m.import(\n    B::of(&self.config),\n);",
            &[],
            "{\n        m.global();\n        m.import(\n            B::of(&self.config),\n        );\n    }",
        );
    }

    #[test]
    fn an_import_goes_before_the_first_later_import() {
        check(
            "{\n        m.import(A);\n        // the features\n        m.import(crate::users::Users);\n    }",
            "m.import(B);",
            &["crate::"],
            "{\n        m.import(A);\n        m.import(B);\n        // the features\n        m.import(crate::users::Users);\n    }",
        );
    }

    #[test]
    fn a_marker_may_end_in_a_trailing_comma() {
        check("{\n        m.import(C::of(1));\n    }", "m.import(B);", &["C::of(1,),"], "{\n        m.import(B);\n        m.import(C::of(1));\n    }");
    }

    #[test]
    fn an_empty_register_on_one_line_is_opened() {
        check("{}", "m.import(B);", &[], "{\n        m.import(B);\n    }");
    }

    #[test]
    fn a_register_on_one_line_stays_on_it() {
        check("{ m.import(A); }", "m.import(B);", &[], "{ m.import(A); m.import(B); }");
        check("{ m.import(A) }", "m.import(B);", &[], "{ m.import(A); m.import(B); }");
        check("{ m.import(C); }", "m.import(B);", &["C"], "{ m.import(B); m.import(C); }");
    }

    #[test]
    fn a_block_a_body_ends_with_is_given_no_semicolon() {
        check(
            "{\n        if yes {\n            m.global();\n        }\n    }",
            "m.import(B);",
            &[],
            "{\n        if yes {\n            m.global();\n        }\n        m.import(B);\n    }",
        );
    }

    #[test]
    fn a_statement_goes_before_the_return_a_body_ends_with() {
        check(
            "{\n        m.global();\n        return;\n    }",
            "m.import(B);",
            &[],
            "{\n        m.global();\n        m.import(B);\n        return;\n    }",
        );
        check("{ return }", "m.import(B);", &[], "{ m.import(B); return }");
    }

    #[test]
    fn a_last_statement_with_no_semicolon_is_given_one() {
        check("{\n        m.import(A)\n    }", "m.import(B);", &[], "{\n        m.import(A);\n        m.import(B);\n    }");
    }

    #[test]
    fn the_name_register_gives_its_module_def_is_used() {
        let source = "impl ulo::Module for M {\n    fn register(&self, def: &mut ModuleDef<'_>) {\n        def.global();\n    }\n}\n";
        let edited = after("src/m.rs", source, &[register("m.import(B);", &[])]);
        assert_eq!(edited, source.replace("def.global();\n", "def.global();\n        def.import(B);\n"));
    }

    #[test]
    fn a_registration_already_there_changes_nothing() {
        check(
            "{\n        m.import(\n            B::of(&self.config, \"b\"),\n        );\n    }",
            "m.import(B::of(&self.config, \"b\"));",
            &[],
            "{\n        m.import(\n            B::of(&self.config, \"b\"),\n        );\n    }",
        );
    }

    #[test]
    fn a_trailing_comma_does_not_make_a_registration_new() {
        let body = "{\n        m.import(B::of(\n            &self.config,\n            \"b\",\n        ));\n    }";
        check(body, "m.import(B::of(&self.config, \"b\"));", &[], body);
    }

    #[test]
    fn a_module_in_a_test_module_is_not_a_candidate() {
        let tests = "\n#[cfg(test)]\nmod tests {\n    impl Module for M {\n        fn register(&self, m: &mut ModuleDef<'_>) {}\n    }\n}\n";
        let source = module("{\n        m.global();\n    }") + tests;
        let edited = after("src/m.rs", &source, &[register("m.import(B);", &[])]);
        assert_eq!(edited, module("{\n        m.global();\n        m.import(B);\n    }") + tests);
    }

    #[test]
    fn no_module_and_two_modules_are_refused() {
        assert_eq!(refused("src/m.rs", "struct M;\n", register("m.import(B);", &[])), "no module `M` found");
        let two = module("{}") + &module("{}");
        assert!(refused("src/m.rs", &two, register("m.import(B);", &[])).starts_with("2 places"));
        let only = Edit::Register { module: ModuleAt::Only { file: "src/m.rs".into() }, statement: "m.import(B);".into(), before: Vec::new() };
        let pair = "#[module]\nstruct A;\n#[module]\nstruct B;\n";
        assert!(refused("src/m.rs", pair, only).starts_with("2 places"));
    }

    #[test]
    fn a_module_named_by_its_file_or_by_main_may_be_written_as_an_attribute() {
        let source = "#[module(providers = [S])]\npub struct M;\n\npub struct S;\n";
        let expected = source.replace("[S])]", "[S], controllers = [http::H])]");
        let only = Edit::Register { module: ModuleAt::Only { file: "src/m.rs".into() }, statement: CONTROLLER.into(), before: Vec::new() };
        assert_eq!(after("src/m.rs", source, &[only]), expected);

        let main = format!("{source}fn main() {{\n    ulo_runtime_tokio::run(M, s());\n}}\n");
        let root = Edit::Register { module: ModuleAt::Root { main: "src/main.rs".into() }, statement: CONTROLLER.into(), before: Vec::new() };
        assert!(after("src/main.rs", &main, &[root]).starts_with(&expected));
    }

    #[track_caller]
    fn attribute(source: &str, statement: &str, before: &[&str], expected: &str) {
        let source = format!("{source}\npub struct M;\n");
        assert_eq!(after("src/m.rs", &source, &[register(statement, before)]), format!("{expected}\npub struct M;\n"));
    }

    const CONTROLLER: &str = "m.controller::<http::H>();";

    #[test]
    fn a_bare_module_attribute_gains_its_parentheses() {
        attribute("#[module]", CONTROLLER, &[], "#[module(controllers = [http::H])]");
        attribute("#[ulo::module]", "m.import(B);", &[], "#[ulo::module(imports = [B])]");
        attribute("#[module()]", CONTROLLER, &[], "#[module(controllers = [http::H])]");
    }

    #[test]
    fn a_missing_list_is_placed_in_the_order_the_macro_registers_in() {
        attribute("#[module(providers = [S], exports = [S])]", CONTROLLER, &[], "#[module(providers = [S], controllers = [http::H], exports = [S])]");
        attribute("#[module(providers = [S])]", CONTROLLER, &[], "#[module(providers = [S], controllers = [http::H])]");
        attribute("#[module(providers = [S], exports = [S],)]", "m.import(B);", &[], "#[module(imports = [B], providers = [S], exports = [S],)]");
        attribute(
            "#[module(\n    providers = [S],\n    exports = [S],\n)]",
            CONTROLLER,
            &[],
            "#[module(\n    providers = [S],\n    controllers = [http::H],\n    exports = [S],\n)]",
        );
    }

    #[test]
    fn an_empty_list_and_a_trailing_comma_are_filled() {
        attribute("#[module(controllers = [])]", CONTROLLER, &[], "#[module(controllers = [http::H])]");
        attribute("#[module(controllers = [a::A,])]", CONTROLLER, &[], "#[module(controllers = [a::A, http::H])]");
        attribute("#[module(controllers = [a::A])]", CONTROLLER, &[], "#[module(controllers = [a::A, http::H])]");
        attribute("#[module(controllers = [\n])]", CONTROLLER, &[], "#[module(controllers = [\n    http::H,\n])]");
    }

    #[test]
    fn a_list_of_a_line_each_gains_a_line_in_order() {
        let list = |entries: &str| format!("#[module(\n    controllers = [\n{entries}    ],\n)]");
        attribute(&list("        ws::W,\n"), CONTROLLER, &["ws::W"], &list("        http::H,\n        ws::W,\n"));
        attribute(&list("        a::A\n"), CONTROLLER, &["ws::W"], &list("        a::A,\n        http::H,\n"));
    }

    #[test]
    fn a_generic_entry_is_one_entry() {
        attribute("#[module(controllers = [G<A, B>])]", "m.controller::<G<A, B>>();", &[], "#[module(controllers = [G<A, B>])]");
        attribute("#[module(controllers = [G<A, B>])]", CONTROLLER, &["B"], "#[module(controllers = [G<A, B>, http::H])]");
    }

    #[test]
    fn an_export_and_a_re_export_go_in_exports() {
        attribute("#[module(exports = [S])]", "m.reexport::<Pool>();", &[], "#[module(exports = [S, reexport Pool])]");
        attribute("#[module(exports = [S])]", "m.export::<T>();", &[], "#[module(exports = [S, T])]");
    }

    #[test]
    fn a_statement_that_registers_nothing_known_is_refused() {
        let reason = refused("src/m.rs", &module("{}"), register("m.global();", &[]));
        assert!(reason.contains("is not an import"), "{reason}");
    }
}

mod mod_lines {
    use super::*;

    fn line(name: &str) -> Edit {
        Edit::Mod { file: "src/m.rs".into(), name: name.into(), public: false }
    }

    #[track_caller]
    fn check(source: &str, name: &str, expected: &str) {
        assert_eq!(after("src/m.rs", source, &[line(name)]), expected);
    }

    #[test]
    fn a_sorted_group_takes_the_line_by_name() {
        check("mod app;\nmod infra;\n", "greetings", "mod app;\nmod greetings;\nmod infra;\n");
        check("mod app;\nmod infra;\n", "users", "mod app;\nmod infra;\nmod users;\n");
        check("//! Head.\nmod b;\n", "a", "//! Head.\nmod a;\nmod b;\n");
        check("// head\nmod b;\n", "a", "// head\nmod a;\nmod b;\n");
        check("use x;\n\n/// B.\n#[rustfmt::skip]\npub mod b;\n", "a", "use x;\n\nmod a;\n/// B.\n#[rustfmt::skip]\npub mod b;\n");
    }

    #[test]
    fn an_unsorted_group_takes_the_line_after_the_last() {
        check("mod infra;\nmod app; // the root\n\nfn main() {}\n", "greetings", "mod infra;\nmod app; // the root\nmod greetings;\n\nfn main() {}\n");
    }

    #[test]
    fn a_test_module_is_not_in_the_group() {
        check("mod app;\n\n#[cfg(test)]\nmod support;\n", "users", "mod app;\nmod users;\n\n#[cfg(test)]\nmod support;\n");
    }

    #[test]
    fn a_file_with_no_mod_line_takes_one() {
        check("use a::B;\n\nfn main() {}\n", "users", "use a::B;\n\nmod users;\n\nfn main() {}\n");
        check("//! Head.\n\nfn main() {}\n", "users", "//! Head.\n\nmod users;\n\nfn main() {}\n");
        check("", "users", "mod users;\n");
    }

    #[test]
    fn a_declared_module_changes_nothing_and_an_inline_one_is_refused() {
        check("pub mod users;\n", "users", "pub mod users;\n");
        assert!(refused("src/m.rs", "mod users {}\n", line("users")).contains("inline"));
    }
}

mod refusals {
    use super::*;

    fn line() -> Edit {
        Edit::Mod { file: "src/m.rs".into(), name: "a".into(), public: false }
    }

    #[test]
    fn a_byte_order_mark_is_refused_in_rust_and_in_toml() {
        assert_eq!(refused("src/m.rs", "\u{feff}mod b;\n", line()), "starts with a byte-order mark");
        let key = Edit::RustVersion { version: "1.90".into() };
        assert_eq!(refused("Cargo.toml", "\u{feff}[package]\nrust-version = \"1.88\"\n", key), "starts with a byte-order mark");
    }

    #[test]
    fn a_shebang_is_refused_and_an_inner_attribute_is_not() {
        assert_eq!(refused("src/m.rs", "#!/usr/bin/env cargo\nmod b;\n", line()), "starts with a `#!` line");
        let attribute = "#![allow(unused)]\nmod b;\n";
        assert_eq!(after("src/m.rs", attribute, &[line()]), "#![allow(unused)]\nmod a;\nmod b;\n");
    }

    #[test]
    fn a_file_that_does_not_parse_or_is_missing_is_refused() {
        assert!(refused("src/m.rs", "fn {\n", line()).starts_with("does not parse"));
        assert_eq!(refused("src/other.rs", "", line()), "does not exist");
        let key = Edit::RustVersion { version: "1.90".into() };
        assert!(refused("Cargo.toml", "[package\n", key).starts_with("does not parse"));
    }

    #[test]
    fn an_edit_that_would_go_into_a_comment_a_string_or_another_item_is_refused() {
        for source in [
            "mod b; /* one\n two */\n",
            "mod b; fn main() {\n}\n",
            "use q;\n/*\nmod old;\n// */\nmod b;\n",
        ] {
            let name = if source.contains("old") { "a" } else { "c" };
            let edit = Edit::Mod { file: "src/m.rs".into(), name: name.into(), public: false };
            assert!(refused("src/m.rs", source, edit).contains("not take effect"), "{source}");
        }
        let register = Edit::Register {
            module: ModuleAt::Named { file: "src/m.rs".into(), name: "M".into() },
            statement: "m.import(B);".into(),
            before: strings(&["crate::"]),
        };
        let source = "impl Module for M {\n    fn register(&self, m: &mut ModuleDef<'_>) {\n        m.import(X::new(\"\n        // z\"));\n        m.import(crate::U);\n    }\n}\n";
        assert!(refused("src/m.rs", source, register).contains("not take effect"));
        let line = Edit::Dependency { table: Table::Dependencies, line: "c = \"1\"".into() };
        let source = "[package]\ndescription = \"\"\"\none\n# two\"\"\"\n[dev-dependencies]\n";
        assert!(refused("Cargo.toml", source, line).contains("not take effect"));
    }

    #[test]
    fn a_path_that_leaves_the_project_or_has_a_second_spelling_is_refused() {
        for file in ["../a.rs", "/a.rs", "src/./a.rs", "src//a.rs"] {
            let project = Project::new(&[]);
            let edit = Edit::Create { file: file.into(), content: String::new() };
            Staged::new(&project.0).stage(&[edit]).expect_err(file);
        }
    }

    #[test]
    fn a_module_with_a_file_of_the_other_form_is_refused() {
        for (held, file) in [("src/a/mod.rs", "src/a.rs"), ("src/a.rs", "src/a/mod.rs")] {
            let project = Project::new(&[(held, "")]);
            let edit = Edit::Create { file: file.into(), content: "struct A;\n".into() };
            assert!(Staged::new(&project.0).stage(&[edit]).expect_err(file).to_string().contains(held));
        }
    }

    #[test]
    fn an_edit_that_would_leave_a_file_unparsable_is_refused() {
        let server = Edit::Server { file: "src/m.rs".into(), expr: "b(".into(), before: Vec::new() };
        assert!(refused("src/m.rs", "fn f() {\n    app.listen();\n}\n", server).starts_with("the edited file would not parse"));
        let section = Edit::Config { file: "c.toml".into(), section: "a b".into(), key: "k".into(), value: "v".into(), before: Vec::new() };
        assert!(refused("c.toml", "", section).starts_with("the edited file would not parse"));
    }

    #[test]
    fn one_refused_edit_stages_none_of_the_batch_and_lists_every_line() {
        let project = Project::new(&[("src/main.rs", "fn main() {}\n"), ("Cargo.toml", "[dependencies]\n")]);
        let mut staged = Staged::new(&project.0);
        let kept = [Edit::Dependency { table: Table::Dependencies, line: "first = \"1\"".into() }];
        staged.stage(&kept).expect("staged");
        let batch = [
            Edit::Dependency { table: Table::Dependencies, line: "second = \"1\"".into() },
            Edit::Create { file: "src/rpc.rs".into(), content: "struct R;\n".into() },
            Edit::Server { file: "src/main.rs".into(), expr: "s()".into(), before: Vec::new() },
        ];
        let refusal = staged.stage(&batch).expect_err("no server site");
        assert_eq!(
            refusal.to_string(),
            "src/main.rs: no `ulo_runtime_tokio::run(..)` or `.listen()` found\nNothing was written. Add these by hand:\n  Cargo.toml\n    in [dependencies]: second = \"1\"\n  src/rpc.rs\n    a new file holding:\n    struct R;\n  src/main.rs\n    the server s()\n"
        );
        staged.commit().expect("the first batch");
        assert_eq!(project.read("Cargo.toml"), "[dependencies]\nfirst = \"1\"\n");
        assert!(!project.0.join("src/rpc.rs").exists());
    }
}

mod line_endings {
    use super::*;

    #[test]
    fn a_crlf_rust_file_stays_crlf() {
        let source = "impl Module for M {\r\n    fn register(&self, m: &mut ModuleDef<'_>) {}\r\n}\r\n";
        let edit = Edit::Register {
            module: ModuleAt::Named { file: "src/m.rs".into(), name: "M".into() },
            statement: "m.import(\n    B,\n);".into(),
            before: Vec::new(),
        };
        let expected = "impl Module for M {\r\n    fn register(&self, m: &mut ModuleDef<'_>) {\r\n        m.import(\r\n            B,\r\n        );\r\n    }\r\n}\r\n";
        assert_eq!(after("src/m.rs", source, &[edit]), expected);
        let line = Edit::Mod { file: "src/m.rs".into(), name: "c".into(), public: false };
        assert_eq!(after("src/m.rs", "mod a; // one\r\nmod b;\r\n", &[line]), "mod a; // one\r\nmod b;\r\nmod c;\r\n");
    }

    #[test]
    fn a_crlf_toml_file_stays_crlf() {
        let edit = Edit::Config { file: "c.toml".into(), section: "b".into(), key: "k".into(), value: "v".into(), before: Vec::new() };
        assert_eq!(after("c.toml", "[a]\r\nk = 1\r\n", &[edit]), "[a]\r\nk = 1\r\n\r\n[b]\r\nk = \"v\"\r\n");
    }
}

mod manifest {
    use super::*;

    fn dependency(line: &str) -> Edit {
        Edit::Dependency { table: Table::Dependencies, line: line.into() }
    }

    #[track_caller]
    fn check(source: &str, line: &str, expected: &str) {
        assert_eq!(after("Cargo.toml", source, &[dependency(line)]), expected);
    }

    #[test]
    fn sorted_dependencies_take_the_line_by_name() {
        let source = "[dependencies]\nserde = \"1\"\n# the framework\nulo = \"=1\"\n\n[dev-dependencies]\n";
        check(source, "tower = \"1\"", "[dependencies]\nserde = \"1\"\ntower = \"1\"\n# the framework\nulo = \"=1\"\n\n[dev-dependencies]\n");
        check(source, "ulo-rpc = \"=1\"", "[dependencies]\nserde = \"1\"\n# the framework\nulo = \"=1\"\nulo-rpc = \"=1\"\n\n[dev-dependencies]\n");
        check(source, "a = \"1\"", "[dependencies]\na = \"1\"\nserde = \"1\"\n# the framework\nulo = \"=1\"\n\n[dev-dependencies]\n");
    }

    #[test]
    fn unsorted_dependencies_take_the_line_last() {
        check(
            "[dependencies]\nz = \"1\" # keep\nb.workspace = true\n\n[dependencies.long]\nversion = \"1\"\n",
            "c = \"1\"",
            "[dependencies]\nz = \"1\" # keep\nb.workspace = true\nc = \"1\"\n\n[dependencies.long]\nversion = \"1\"\n",
        );
        check("[dependencies]\n", "c = \"1\"", "[dependencies]\nc = \"1\"\n");
        check("[dependencies]", "c = \"1\"", "[dependencies]\nc = \"1\"");
    }

    #[test]
    fn a_crate_already_listed_is_left_as_written() {
        for source in [
            "[dependencies]\nc = \"0.5\"\n",
            "[dependencies]\nc = { version = \"1\", features = [\"x\", \"y\"] }\n",
            "[dependencies.c]\nversion = \"1\"\nfeatures = [\"x\"]\n\n[dependencies]\n",
        ] {
            let line = match source.contains("features") {
                true => "c = { version = \"1\", features = [\"x\"] }",
                false => "c = \"1\"",
            };
            check(source, line, source);
        }
    }

    #[test]
    fn an_optional_dependency_is_refused() {
        let source = "[dependencies]\nc = { version = \"1\", optional = true }\n";
        let why = refused("Cargo.toml", source, dependency("c = \"1\""));
        assert!(why.contains("optional"), "{why}");
    }

    #[test]
    fn a_listed_crate_without_the_feature_or_under_another_name_is_refused() {
        let line = dependency("c = { version = \"1\", features = [\"x\"] }");
        assert!(refused("Cargo.toml", "[dependencies]\nc = \"1\"\n", line.clone()).contains("feature `x`"));
        let renamed = "[dependencies]\nother = { package = \"c\", version = \"1\" }\n";
        assert!(refused("Cargo.toml", renamed, line.clone()).contains("`other`"));
        assert!(refused("Cargo.toml", "dependencies = { a = \"1\" }\n", line).contains("section"));
    }

    #[test]
    fn a_table_with_headers_of_its_entries_alone_is_given_its_own() {
        check(
            "[package]\nname = \"a\"\n\n[dependencies.serde]\nversion = \"1\"\n",
            "c = \"1\"",
            "[package]\nname = \"a\"\n\n[dependencies.serde]\nversion = \"1\"\n\n[dependencies]\nc = \"1\"\n",
        );
    }

    #[test]
    fn a_missing_table_goes_before_dev_dependencies() {
        let build = Edit::Dependency { table: Table::BuildDependencies, line: "b = \"1\"".into() };
        let source = "[dependencies]\na = \"1\"\n\n[dev-dependencies]\nt = \"1\"\n";
        assert_eq!(
            after("Cargo.toml", source, std::slice::from_ref(&build)),
            "[dependencies]\na = \"1\"\n\n[build-dependencies]\nb = \"1\"\n\n[dev-dependencies]\nt = \"1\"\n"
        );
        assert_eq!(after("Cargo.toml", "[package]\n", &[build]), "[package]\n\n[build-dependencies]\nb = \"1\"\n");
    }

    #[test]
    fn rust_version_is_raised_and_never_lowered() {
        let raise = Edit::RustVersion { version: "1.94".into() };
        let source = "[package]\nrust-version = \"1.88\" # floor\n";
        assert_eq!(after("Cargo.toml", source, std::slice::from_ref(&raise)), "[package]\nrust-version = \"1.94\" # floor\n");
        for kept in ["[package]\nrust-version = \"1.94.1\"\n", "[package]\nrust-version = \"1.100\"\n", "[package]\nname = \"a\"\n"] {
            assert_eq!(after("Cargo.toml", kept, std::slice::from_ref(&raise)), kept);
        }
        assert!(refused("Cargo.toml", "[package]\nrust-version.workspace = true\n", raise).contains("not written as a version"));
    }
}

mod config {
    use super::*;

    fn setting(section: &str, before: &[&str]) -> Edit {
        Edit::Config { file: "c.toml".into(), section: section.into(), key: "url".into(), value: "u".into(), before: strings(before) }
    }

    #[track_caller]
    fn check(source: &str, section: &str, before: &[&str], expected: &str) {
        assert_eq!(after("c.toml", source, &[setting(section, before)]), expected);
    }

    #[test]
    fn a_new_section_goes_last() {
        check("[http]\naddress = \"a\"\n", "rpc.nats", &[], "[http]\naddress = \"a\"\n\n[rpc.nats]\nurl = \"u\"\n");
        check("", "database", &[], "[database]\nurl = \"u\"\n");
    }

    #[test]
    fn a_new_section_goes_before_a_later_one_and_under_the_file_header() {
        check(
            "# Read by main.\n[grpc]\naddress = \"a\"\n\n[database]\n",
            "http",
            &["grpc", "database"],
            "# Read by main.\n[http]\nurl = \"u\"\n\n[grpc]\naddress = \"a\"\n\n[database]\n",
        );
        check(
            "[http]\n\n# the store\n[database]\n",
            "grpc",
            &["database"],
            "[http]\n\n[grpc]\nurl = \"u\"\n\n# the store\n[database]\n",
        );
    }

    #[test]
    fn a_section_keeps_a_key_it_has_and_takes_one_it_lacks() {
        check("[database]\nurl = \"mine\"\n", "database", &[], "[database]\nurl = \"mine\"\n");
        check("[database]\npool = 1\n\n[x]\n", "database", &[], "[database]\npool = 1\nurl = \"u\"\n\n[x]\n");
    }

    #[test]
    fn a_path_not_written_as_a_section_is_refused() {
        for source in ["rpc = { nats = {} }\n", "rpc.nats.url = \"a\"\n", "[rpc]\nnats = { }\n"] {
            assert!(refused("c.toml", source, setting("rpc.nats", &[])).contains("section"), "{source}");
        }
    }
}

mod settings {
    use super::*;

    fn setting(path: &[&str], before: &[&str]) -> Edit {
        Edit::Settings { file: "src/i.rs".into(), root: "AppConfig".into(), path: strings(path), key: "url".into(), before: strings(before) }
    }

    fn config(name: &str, fields: &str) -> String {
        format!("#[derive(Clone, Debug, Default, Deserialize)]\npub struct {name} {{\n{fields}}}")
    }

    const USE: &str = "use serde::Deserialize;\n\n";

    #[test]
    fn a_missing_section_adds_a_field_and_its_structs_after_the_one_before() {
        let source = format!("{USE}{}\n\n{}\n", config("AppConfig", "    pub http: HttpConfig,\n"), config("HttpConfig", "    pub url: String,\n"));
        let expected = format!(
            "{USE}{}\n\n{}\n\n{}\n\n{}\n",
            config("AppConfig", "    pub http: HttpConfig,\n    pub rpc: RpcConfig,\n"),
            config("HttpConfig", "    pub url: String,\n"),
            config("RpcConfig", "    pub nats: NatsConfig,\n"),
            config("NatsConfig", "    pub url: String,\n"),
        );
        assert_eq!(after("src/i.rs", &source, &[setting(&["rpc", "nats"], &[])]), expected);
    }

    #[test]
    fn a_section_earlier_in_the_catalog_goes_first() {
        let source = format!("{USE}{}\n\n{}\n", config("AppConfig", "    pub rpc: RpcConfig,\n"), config("RpcConfig", "    pub url: String,\n"));
        let expected = format!(
            "{USE}{}\n\n{}\n\n{}\n",
            config("AppConfig", "    pub http: HttpConfig,\n    pub rpc: RpcConfig,\n"),
            config("HttpConfig", "    pub url: String,\n"),
            config("RpcConfig", "    pub url: String,\n"),
        );
        assert_eq!(after("src/i.rs", &source, &[setting(&["http"], &["rpc"])]), expected);
    }

    #[test]
    fn an_existing_segment_is_descended_into_and_an_existing_key_kept() {
        let source = format!("{USE}{}\n\n{}\n", config("AppConfig", "    pub rpc: RpcConfig,\n"), config("RpcConfig", ""));
        let edited = after("src/i.rs", &source, &[setting(&["rpc"], &[])]);
        assert_eq!(edited, source.replace(&config("RpcConfig", ""), &config("RpcConfig", "    pub url: String,\n")));
        assert_eq!(after("src/i.rs", &edited, &[setting(&["rpc"], &[])]), edited);
    }

    #[test]
    fn a_field_list_with_no_trailing_comma_or_no_field_is_completed() {
        let check = |source: &str, expected: &str| {
            assert_eq!(after("src/i.rs", source, &[setting(&[], &[])]), expected, "{source}");
        };
        check("struct AppConfig {\n    a: u8 // one\n}\n", "struct AppConfig {\n    a: u8, // one\n    pub url: String,\n}\n");
        check("struct AppConfig {}\n", "struct AppConfig {\n    pub url: String,\n}\n");
        check("struct AppConfig { a: u8 }\n", "struct AppConfig { a: u8, pub url: String }\n");
        check("struct AppConfig { a: u8, }\n", "struct AppConfig { a: u8,  pub url: String }\n");
    }

    #[test]
    fn a_file_that_does_not_import_deserialize_gets_the_full_path() {
        let edited = after("src/i.rs", "struct AppConfig {}\n", &[setting(&["http"], &[])]);
        assert!(edited.contains("#[derive(Clone, Debug, Default, serde::Deserialize)]\npub struct HttpConfig"), "{edited}");
    }

    #[test]
    fn a_new_struct_derives_what_the_struct_holding_it_does() {
        let source = "#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]\nstruct AppConfig {}\n";
        let edited = after("src/i.rs", source, &[setting(&["http"], &[])]);
        assert!(edited.contains("#[derive(Clone, Debug, Default, serde::Deserialize, PartialEq, serde::Serialize)]\npub struct HttpConfig"), "{edited}");
    }

    #[test]
    fn a_struct_written_out_field_by_field_is_refused() {
        for literal in ["AppConfig { a: 1 }", "Self { a: 1 }"] {
            let source = format!("struct AppConfig {{ a: u8 }}\nimpl Default for AppConfig {{ fn default() -> Self {{ {literal} }} }}\n");
            assert!(refused("src/i.rs", &source, setting(&["http"], &[])).contains("field by field"), "{source}");
        }
    }

    #[test]
    fn a_taken_name_or_a_missing_root_is_refused() {
        let alias = "struct AppConfig {}\ntype HttpConfig = u8;\n";
        assert!(refused("src/i.rs", alias, setting(&["http"], &[])).contains("already exists"));
        let taken = "struct AppConfig {}\nstruct HttpConfig;\n";
        assert!(refused("src/i.rs", taken, setting(&["http"], &[])).contains("already exists"));
        assert!(refused("src/i.rs", "struct Other;\n", setting(&["http"], &[])).contains("`AppConfig`"));
    }
}

mod commit {
    use super::*;

    fn create(file: &str) -> Edit {
        Edit::Create { file: file.into(), content: "struct A;\n".into() }
    }

    fn line(file: &str) -> Edit {
        Edit::Mod { file: file.into(), name: "a".into(), public: false }
    }

    #[test]
    fn nothing_is_written_before_commit() {
        let project = Project::new(&[("src/m.rs", "")]);
        let mut staged = Staged::new(&project.0);
        staged.stage(&[line("src/m.rs"), create("src/m/a.rs")]).expect("staged");
        assert_eq!(project.read("src/m.rs"), "");
        assert!(!project.0.join("src/m").exists());
        staged.commit().expect("written");
        assert_eq!(project.read("src/m.rs"), "mod a;\n");
        assert_eq!(project.read("src/m/a.rs"), "struct A;\n");
    }

    #[test]
    fn a_new_file_that_would_replace_another_is_refused() {
        assert_eq!(refused("src/a.rs", "struct B;\n", create("src/a.rs")), "already exists");
        let project = Project::new(&[("src/a.rs", "struct A;\n")]);
        let changes = Staged::new(&project.0).stage(&[create("src/a.rs")]).expect("the same content");
        assert!(!changes[0].changed);
    }

    #[test]
    fn a_new_file_that_appeared_since_staging_is_not_overwritten() {
        let project = Project::new(&[("src/m.rs", "")]);
        let mut staged = Staged::new(&project.0);
        staged.stage(&[line("src/m.rs"), create("src/n.rs")]).expect("staged");
        fs::write(project.0.join("src/n.rs"), "theirs").expect("written");
        staged.commit().expect_err("the file exists");
        assert_eq!(project.read("src/n.rs"), "theirs");
        assert_eq!(project.read("src/m.rs"), "");
    }

    #[test]
    fn an_edited_file_that_changed_since_staging_stops_the_commit() {
        let project = Project::new(&[("src/m.rs", "")]);
        let mut staged = Staged::new(&project.0);
        staged.stage(&[line("src/m.rs"), create("src/n.rs")]).expect("staged");
        fs::write(project.0.join("src/m.rs"), "mod b;\n").expect("written");
        let error = staged.commit().expect_err("changed");
        assert!(error.to_string().contains("changed while"), "{error}");
        assert_eq!(project.read("src/m.rs"), "mod b;\n");
        assert!(!project.0.join("src/n.rs").exists());
    }

    /// The second edited file cannot be replaced: a directory holds the temporary file's name.
    #[test]
    fn a_failed_write_puts_back_what_was_edited_and_removes_what_was_created() {
        let project = Project::new(&[("a.rs", ""), ("b.rs", "")]);
        let mut staged = Staged::new(&project.0);
        staged.stage(&[line("a.rs"), line("b.rs"), create("new/deep/c.rs")]).expect("staged");
        fs::create_dir(project.0.join(format!(".b.rs.ulo-{}", std::process::id()))).expect("a directory");
        let error = staged.commit().expect_err("b.rs cannot be written");
        assert!(format!("{error:#}").starts_with("nothing was changed: Failed to write b.rs"), "{error:#}");
        assert_eq!(project.read("a.rs"), "");
        assert_eq!(project.read("b.rs"), "");
        assert!(!project.0.join("new").exists());
    }

    #[cfg(unix)]
    #[test]
    fn an_edited_file_keeps_its_permissions_and_its_symlink() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let project = Project::new(&[("real.rs", "")]);
        fs::set_permissions(project.0.join("real.rs"), fs::Permissions::from_mode(0o640)).expect("set");
        symlink(project.0.join("real.rs"), project.0.join("link.rs")).expect("a link");
        let mut staged = Staged::new(&project.0);
        staged.stage(&[line("link.rs")]).expect("staged");
        staged.commit().expect("written");
        assert!(fs::symlink_metadata(project.0.join("link.rs")).expect("there").is_symlink());
        assert_eq!(project.read("real.rs"), "mod a;\n");
        assert_eq!(fs::metadata(project.0.join("real.rs")).expect("there").permissions().mode() & 0o777, 0o640);
    }
}
