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

pub(super) fn route_label(endpoint: &Endpoint) -> Option<String> {
    endpoint.ssh_bastion().map(|alias| tf("SSH via {}", &[&alias]))
}

pub(super) fn address_label(endpoint: &Endpoint) -> String {
    let address = workspace::display_text(&endpoint.address());
    if let Some(route) = route_label(endpoint) { format!("{address} · {route}") } else { address }
}
