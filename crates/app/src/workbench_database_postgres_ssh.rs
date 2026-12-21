//! Select the OpenSSH host used to reach a configured database.

use super::*;

const MAX_HOST_CHOICES: usize = 128;

impl DatabasePage {
    pub(super) fn prompt_postgres_ssh(&mut self, endpoint: Endpoint, window: &mut Window, cx: &mut Context<Self>) {
        self.choose_postgres_ssh(endpoint, window, cx, Self::prompt_postgres_trust);
    }

    pub(super) fn choose_postgres_ssh(
        &mut self,
        endpoint: Endpoint,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_choose: impl Fn(&mut Self, Endpoint, &mut Window, &mut Context<Self>) + Clone + 'static,
    ) {
        self.dismiss_postgres_picker(window, cx);
        let (work, _) = self.postgres.start_work(WorkKind::SshHosts);
        let task = cx.background_spawn(async { crate::ssh_hosts::list_hosts() });
        cx.spawn_in(window, async move |this, cx| {
            let hosts = task.await;
            this.update_in(cx, |page, window, cx| {
                if page.postgres.finish_work(work) && cx.global::<Settings>().database_enabled {
                    page.pick_postgres_ssh(endpoint, hosts, window, cx, on_choose);
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn pick_postgres_ssh(
        &mut self,
        endpoint: Endpoint,
        mut hosts: Vec<crate::ssh_hosts::SshHost>,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_choose: impl Fn(&mut Self, Endpoint, &mut Window, &mut Context<Self>) + Clone + 'static,
    ) {
        hosts.sort_unstable_by(|first, second| first.alias.cmp(&second.alias));
        let routes = hosts
            .into_iter()
            .filter_map(|host| {
                let route = endpoint.clone().with_ssh_bastion(Some(&host.alias))?;
                let item = pick_item(&host.alias, host.hostname.as_deref().map(workspace::display_text));
                Some((route, item))
            })
            .take(MAX_HOST_CHOICES)
            .collect::<Vec<_>>();
        let (routes, mut items): (Vec<_>, Vec<_>) = routes.into_iter().unzip();
        items.push(pick_item(t("Enter an SSH alias…"), None));
        let current = routes.iter().position(|route| route.ssh_bastion() == endpoint.ssh_bastion());
        let initial = current.map(|index| Pick::Item { source: 0, index });
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Choose an SSH bastion"), "", initial, cx));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                if let Pick::Item { source: 0, index } = pick {
                    if let Some(route) = routes.get(index) {
                        on_choose(page, route.clone(), window, cx);
                    } else if index == routes.len() {
                        page.prompt_postgres_ssh_alias(endpoint.clone(), window, cx, on_choose.clone());
                    }
                }
            },
            window,
            cx,
        );
    }

    fn prompt_postgres_ssh_alias(
        &mut self,
        endpoint: Endpoint,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_choose: impl Fn(&mut Self, Endpoint, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let source = Source::Input { verb: t("Use SSH bastion"), kind: InputKind::Text };
        let initial = endpoint.ssh_bastion().unwrap_or_default();
        let picker = cx.new(|cx| {
            Picker::new(vec![source], t("SSH bastion alias"), initial, None, cx).with_message(t("Use a host alias from your OpenSSH configuration."))
        });
        self.set_postgres_picker(
            picker,
            move |page, picker, _, window, cx| {
                let alias = picker.read(cx).query().trim();
                if let Some(route) = endpoint.clone().with_ssh_bastion(Some(alias)) {
                    on_choose(page, route, window, cx);
                } else {
                    page.postgres.notice = Some(Notice::Failed(driver::ProbeError::Ssh(driver::SshIssue::InvalidAlias)));
                    cx.notify();
                }
            },
            window,
            cx,
        );
    }
}

impl DatabasePage {
    /// Edit the jump hosts before a route's bastion: add one from the OpenSSH configuration or by alias, move one
    /// earlier or later, or remove one. Each change returns to this list, and Done hands the route to `on_done`.
    pub(super) fn edit_postgres_ssh_jumps(
        &mut self,
        endpoint: Endpoint,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_done: impl Fn(&mut Self, Endpoint, &mut Window, &mut Context<Self>) + Clone + 'static,
    ) {
        if endpoint.ssh_bastion().is_none() {
            return;
        }
        let count = endpoint.ssh_jumps().len();
        let mut items: Vec<_> = endpoint
            .ssh_jumps()
            .iter()
            .enumerate()
            .map(|(index, alias)| pick_item(&format!("{}. {}", index + 1, workspace::display_text(alias)), None))
            .collect();
        let add = (count < MAX_SSH_JUMPS).then(|| {
            items.push(pick_item(t("Add a jump host…"), None));
            items.len() - 1
        });
        let done = items.len();
        items.push(pick_item(t("Done"), None));
        let mut message = t("Jump hosts connect in this order before the SSH bastion, up to three.").to_owned();
        if let Some(route) = route_label(&endpoint) {
            message = format!("{route}\n{message}");
        }
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("SSH jump hosts"), "", None, cx).with_message(message));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| match pick {
                Pick::Item { source: 0, index } if index < count => page.edit_postgres_ssh_jump(endpoint.clone(), index, window, cx, on_done.clone()),
                Pick::Item { source: 0, index } if Some(index) == add => page.choose_postgres_ssh_jump(endpoint.clone(), window, cx, on_done.clone()),
                Pick::Item { source: 0, index } if index == done => on_done(page, endpoint.clone(), window, cx),
                _ => {}
            },
            window,
            cx,
        );
    }

    /// Move or remove the jump host at `index`, then return to the list.
    fn edit_postgres_ssh_jump(
        &mut self,
        endpoint: Endpoint,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_done: impl Fn(&mut Self, Endpoint, &mut Window, &mut Context<Self>) + Clone + 'static,
    ) {
        let jumps = endpoint.ssh_jumps().to_vec();
        let Some(alias) = jumps.get(index) else { return };
        let mut changes = Vec::new();
        if index > 0 {
            let mut moved = jumps.clone();
            moved.swap(index - 1, index);
            changes.push((t("Move earlier"), moved));
        }
        if index + 1 < jumps.len() {
            let mut moved = jumps.clone();
            moved.swap(index, index + 1);
            changes.push((t("Move later"), moved));
        }
        let mut removed = jumps.clone();
        removed.remove(index);
        changes.push((t("Remove jump host"), removed));
        let mut items: Vec<_> = changes.iter().map(|(label, _)| pick_item(label, None)).collect();
        items.push(pick_item(t("Back"), None));
        let title = tf("Jump host {}", &[&workspace::display_text(alias)]);
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], &title, "", None, cx));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                let Pick::Item { source: 0, index } = pick else { return };
                let revised = match changes.get(index) {
                    Some((_, jumps)) => endpoint.clone().with_ssh_jumps(jumps),
                    None => Some(endpoint.clone()),
                };
                if let Some(revised) = revised {
                    page.edit_postgres_ssh_jumps(revised, window, cx, on_done.clone());
                }
            },
            window,
            cx,
        );
    }

    /// Add a jump host after the others, nearest the bastion: from the OpenSSH configuration or by alias.
    fn choose_postgres_ssh_jump(
        &mut self,
        endpoint: Endpoint,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_done: impl Fn(&mut Self, Endpoint, &mut Window, &mut Context<Self>) + Clone + 'static,
    ) {
        let (work, _) = self.postgres.start_work(WorkKind::SshHosts);
        let task = cx.background_spawn(async { crate::ssh_hosts::list_hosts() });
        cx.spawn_in(window, async move |this, cx| {
            let hosts = task.await;
            this.update_in(cx, |page, window, cx| {
                if page.postgres.finish_work(work) && cx.global::<Settings>().database_enabled {
                    page.pick_postgres_ssh_jump(endpoint, hosts, window, cx, on_done);
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn pick_postgres_ssh_jump(
        &mut self,
        endpoint: Endpoint,
        mut hosts: Vec<crate::ssh_hosts::SshHost>,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_done: impl Fn(&mut Self, Endpoint, &mut Window, &mut Context<Self>) + Clone + 'static,
    ) {
        hosts.sort_unstable_by(|first, second| first.alias.cmp(&second.alias));
        let added = |endpoint: &Endpoint, alias: &str| {
            let mut jumps = endpoint.ssh_jumps().to_vec();
            jumps.push(alias.to_owned());
            endpoint.clone().with_ssh_jumps(&jumps)
        };
        let routes = hosts
            .into_iter()
            .filter_map(|host| {
                let route = added(&endpoint, &host.alias)?;
                Some((route, pick_item(&host.alias, host.hostname.as_deref().map(workspace::display_text))))
            })
            .take(MAX_HOST_CHOICES)
            .collect::<Vec<_>>();
        let (routes, mut items): (Vec<_>, Vec<_>) = routes.into_iter().unzip();
        items.push(pick_item(t("Enter an SSH alias…"), None));
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Choose a jump host"), "", None, cx));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                let Pick::Item { source: 0, index } = pick else { return };
                if let Some(route) = routes.get(index) {
                    page.edit_postgres_ssh_jumps(route.clone(), window, cx, on_done.clone());
                } else if index == routes.len() {
                    page.prompt_postgres_ssh_jump_alias(endpoint.clone(), window, cx, on_done.clone());
                }
            },
            window,
            cx,
        );
    }

    fn prompt_postgres_ssh_jump_alias(
        &mut self,
        endpoint: Endpoint,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_done: impl Fn(&mut Self, Endpoint, &mut Window, &mut Context<Self>) + Clone + 'static,
    ) {
        let source = Source::Input { verb: t("Add jump host"), kind: InputKind::Text };
        let picker =
            cx.new(|cx| Picker::new(vec![source], t("Jump host alias"), "", None, cx).with_message(t("Use a host alias from your OpenSSH configuration.")));
        self.set_postgres_picker(
            picker,
            move |page, picker, _, window, cx| {
                let alias = picker.read(cx).query().trim().to_owned();
                let mut jumps = endpoint.ssh_jumps().to_vec();
                jumps.push(alias);
                if let Some(route) = endpoint.clone().with_ssh_jumps(&jumps) {
                    page.edit_postgres_ssh_jumps(route, window, cx, on_done.clone());
                } else {
                    page.postgres.notice = Some(Notice::Failed(driver::ProbeError::Ssh(driver::SshIssue::InvalidAlias)));
                    cx.notify();
                }
            },
            window,
            cx,
        );
    }
}

pub(super) fn route_label(endpoint: &Endpoint) -> Option<String> {
    endpoint.ssh_bastion().map(|alias| tf("SSH via {}", &[&route_chain(endpoint, alias)]))
}

/// The hops of a route in the order they connect: the jump hosts, then the bastion.
fn route_chain(endpoint: &Endpoint, bastion: &str) -> String {
    endpoint.ssh_jumps().iter().map(String::as_str).chain([bastion]).map(workspace::display_text).collect::<Vec<_>>().join(" → ")
}

/// The jump hosts of a route for a settings row: in order, or none.
pub(super) fn jumps_label(endpoint: &Endpoint) -> String {
    if endpoint.ssh_jumps().is_empty() {
        t("None").to_owned()
    } else {
        endpoint.ssh_jumps().iter().map(|alias| workspace::display_text(alias)).collect::<Vec<_>>().join(" → ")
    }
}

pub(super) fn address_label(endpoint: &Endpoint) -> String {
    let address = workspace::display_text(&endpoint.address());
    if let Some(route) = route_label(endpoint) { format!("{address} · {route}") } else { address }
}
