//! `ModuleDef::controller_with`: a controller's handlers mounted by a closure its module builds,
//! in place of a `Handlers` impl (transports DESIGN §2.5, X3). The closure reads what the module
//! value holds; a `Handlers` impl the type has is not called for that registration; and two
//! registrations of one controller type, in two modules, each mount what their own closure mounts,
//! `HandlerInfo` and the wiring reports naming each by its module. A read a closure declares
//! through `Dependencies::handler_param` is labelled after the parameter.

#[macro_use]
mod common;

use common::*;
use ulo::scope::{Auto, Singleton};
use ulo::{Dep, Dependencies, EnhancerSpec, Ext, HandlerSpec, Inputs, Module, ModuleDef, ModuleIdentity, Transport, WiringError};

struct A;
struct X;
struct Y;
struct User;
struct Addr;

reader!(Page, Auto);

impl ulo::Controller for Page {}

controller!(HasImpl, Auto, [], |m| m.handler::<TA, _>(HandlerSpec::new("from_impl", ())));

/// A configured module whose one controller serves the route the module value holds.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Section {
    route: &'static str,
}

impl Module for Section {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_value(self)
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        let route = self.route;
        m.controller_with::<Page>(move |mount| mount.handler::<TA, _>(HandlerSpec::new("show", ()).route(route)));
    }
}

#[test]
fn a_closure_mount_serves_the_route_its_module_value_holds() {
    let app = wires(Mod::<A>::new(|m| {
        m.import(Section { route: "/a" });
        m.import(Section { route: "/b" });
    }));
    let handlers = app.handlers();
    let seen: Vec<(String, &str, Option<&str>, String)> = handlers
        .iter()
        .map(|info| (info.controller().to_string(), info.name(), info.route(), info.module_name().to_string()))
        .collect();
    assert_eq!(
        seen,
        [
            ("Page".to_owned(), "show", Some("/a"), "Section".to_owned()),
            ("Page".to_owned(), "show", Some("/b"), "Section #2".to_owned()),
        ]
    );
    assert!(*handlers[0].module() == ModuleIdentity::of_value(&Section { route: "/a" }), "the first registration's module");
    assert!(*handlers[1].module() == ModuleIdentity::of_value(&Section { route: "/b" }), "the second registration's module");
}

#[test]
fn a_handlers_impl_is_not_called_for_a_closure_registration() {
    let app = wires(Mod::<A>::new(|m| {
        m.controller_with::<HasImpl>(|mount| mount.handler::<TA, _>(HandlerSpec::new("from_closure", ())));
    }));
    let names: Vec<&str> = app.handlers().iter().map(|info| info.name()).collect();
    assert_eq!(names, ["from_closure"]);
}

#[test]
fn a_closure_mounting_nothing_registers_a_controller_with_no_handler() {
    let app = wires(Mod::<A>::new(|m| {
        m.controller_with::<Page>(|_mount| {});
    }));
    assert!(app.handlers().is_empty());
}

/// Seeds `Addr`; `Bare` does not.
struct Seeds;

impl Transport for Seeds {
    const KEY: &'static str = "seeds";
    type Cx = ();
    type Reply = ();

    fn inputs(d: &mut Inputs) {
        d.input::<Addr>();
    }
}

struct Bare;

impl Transport for Bare {
    const KEY: &'static str = "bare";
    type Cx = ();
    type Reply = ();
}

/// A handler named `h` on `Bare` at `route`, reading `Addr` through a parameter named `addr`.
fn reads_addr(route: &'static str) -> impl Fn(&mut ulo::Mount<'_>) + Send + Sync + 'static {
    move |mount| {
        let mut reads = Dependencies::default();
        reads.handler_param("addr", |d| {
            d.add::<Dep<Addr>>();
        });
        mount.handler::<Bare, _>(HandlerSpec::new("h", ()).route(route).dependencies(reads));
    }
}

#[test]
fn two_registrations_of_one_controller_report_their_input_reads_by_module() {
    let errors = wire_err(Mod::<A>::new(|m| {
        m.input::<Addr>().seeded_by::<Seeds>();
        m.import(Mod::<X>::new(|m| {
            m.controller_with::<Page>(reads_addr("/x"));
        }));
        m.import(Mod::<Y>::new(|m| {
            m.controller_with::<Page>(reads_addr("/y"));
        }));
    }));
    let found = entries!(errors, WiringError::InputNotSeeded { handler, module, steps, .. }
        => (handler.clone(), module.to_string(), steps.clone()));
    assert_eq!(errors.len(), 2, "{errors}");
    let step = vec!["Dep<Addr> (param `addr`)".to_owned()];
    assert_eq!(
        found,
        [("Page::h".to_owned(), mod_name::<X>(), step.clone()), ("Page::h".to_owned(), mod_name::<Y>(), step)],
        "one entry per registration, each naming its module and the parameter `handler_param` named"
    );
    let text = errors.to_string();
    for module in [mod_name::<X>(), mod_name::<Y>()] {
        assert!(text.contains(&format!("the Bare handler Page::h in {module}")), "{text}");
    }
}

/// A handler named `h` on `TA` whose method-tier guard is a singleton closure reading `Ext<User>`.
fn singleton_guard(mount: &mut ulo::Mount<'_>) {
    let mut spec = EnhancerSpec::<TA>::new();
    spec.guard_with_in::<Singleton, _, _>(|_user: Ext<User>| async { GuardA });
    mount.handler::<TA, _>(HandlerSpec::new("h", ()).method(spec));
}

#[test]
fn two_registrations_of_one_controller_report_their_closure_scopes_by_module() {
    let errors = wire_err(Mod::<A>::new(|m| {
        m.import(Mod::<X>::new(|m| {
            m.controller_with::<Page>(singleton_guard);
        }));
        m.import(Mod::<Y>::new(|m| {
            m.controller_with::<Page>(|mount| {
                singleton_guard(mount);
                mount.handler::<TA, _>(HandlerSpec::new("other", ()));
            });
        }));
    }));
    let found = entries!(errors, WiringError::ClosureScopeViolation { closure, module, .. } => (closure.clone(), module.to_string()));
    assert_eq!(errors.len(), 2, "{errors}");
    let closure = "method-level guard #1 of Page::h".to_owned();
    assert_eq!(found, [(closure.clone(), mod_name::<X>()), (closure, mod_name::<Y>())]);
    let text = errors.to_string();
    for module in [mod_name::<X>(), mod_name::<Y>()] {
        assert!(text.contains(&format!("method-level guard #1 of Page::h in {module} (TA)")), "{text}");
    }
}
