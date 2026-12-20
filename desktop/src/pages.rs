//! The window's content: the sidebar on the left, the chosen page on the
//! right; before the first connection, the setup screen.

use nsh_base::{theme, title_bar};
use nsh_core::prelude::*;
use tide_sync::api::{Api, ServerDir};

use crate::ui::*;
use crate::{Ctx, Doing, Group, Info, Page, Row, Status, cloud, config, folder_name, open_folder, server_side};

/// The height of the bars at the window's top, its buttons centered in it.
pub const BAR: f32 = 48.0;
const SIDEBAR: f32 = 232.0;

pub fn shell(cx: Ctx) -> impl IntoElement {
    view()
        .flex_1()
        .flex_row()
        .bg(move || theme().background)
        .text_color(move || theme().foreground)
        .child(
            when(move || cx.configured.get(), move || {
                view().flex_1().flex_row().child(sidebar(cx)).child(
                    // A page is made anew when another is chosen.
                    view().flex_1().min_w(px(0.0)).child(each(
                        move || vec![cx.page.get()],
                        |p: &Page| p.clone(),
                        move |p, _| match p.get_untracked() {
                            Page::Overview => overview(cx).into_element(),
                            Page::Activity => activity(cx).into_element(),
                            Page::Folder(local) => folder(cx, local).into_element(),
                            Page::Add => add(cx).into_element(),
                            Page::Settings => settings(cx).into_element(),
                        },
                    )),
                )
            })
            .otherwise(move || setup(cx)),
        )
}

// ---- the sidebar ----

fn side() -> View {
    view()
        .w(px(SIDEBAR))
        .flex_shrink_0()
        .bg(move || theme().sidebar)
        .border_r_1()
        .border_color(move || theme().sidebar_border)
}

fn brand() -> impl IntoElement {
    title_bar().child(
        view()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .h(px(BAR))
            .px(px(18.0))
            .child(logo(22.0))
            .child(text("Tide").text_size(px(15.0)).font_weight(FontWeight::BOLD)),
    )
}

/// A row of the sidebar, highlighted while its page shows.
fn nav_row(cx: Ctx, page: Page) -> View {
    let target = page.clone();
    let chosen = move || cx.page.get() == page;
    let fill = chosen.clone();
    view()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .h(px(34.0))
        .px(px(10.0))
        .rounded(px(8.0))
        .cursor_pointer()
        .bg(move || if fill() { theme().sidebar_accent } else { theme().sidebar_accent.opacity(0.0) })
        .hover(|s| s.bg(theme().sidebar_accent))
        .text_color(move || if chosen() { theme().sidebar_accent_foreground } else { theme().sidebar_foreground })
        .on_press(move || cx.go(target.clone()))
}

fn nav_label(t: impl IntoReactive<SharedString>) -> impl IntoElement {
    text(t).text_size(px(13.0)).font_weight(FontWeight::MEDIUM).truncate().flex_1()
}

fn sidebar(cx: Ctx) -> impl IntoElement {
    side()
        .child(brand())
        .child(
            view()
                .px(px(10.0))
                .pt(px(6.0))
                .gap(px(2.0))
                .child(nav_row(cx, Page::Overview).child(icon("overview", 17.0)).child(nav_label("概览")))
                .child(
                    nav_row(cx, Page::Activity).child(icon("activity", 17.0)).child(nav_label("活动")).child(when(
                        move || attention(cx) > 0,
                        move || {
                            view()
                                .h(px(18.0))
                                .min_w(px(18.0))
                                .px(px(5.0))
                                .rounded(px(9.0))
                                .items_center()
                                .justify_center()
                                .bg(move || theme().destructive.opacity(0.14))
                                .child(
                                    text(move || attention(cx).to_string())
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(move || theme().destructive),
                                )
                        },
                    )),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .pl(px(20.0))
                .pr(px(12.0))
                .pt(px(18.0))
                .pb(px(4.0))
                .child(
                    text("同步的文件夹")
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .flex_1()
                        .text_color(muted),
                )
                .child(icon_button("plus", "添加文件夹", move || cx.go(Page::Add))),
        )
        .child(
            scroll().flex_1().child(view().px(px(10.0)).gap(px(2.0)).child(each(
                move || cx.folders(),
                |f: &config::Folder| f.local.clone(),
                move |f, _| {
                    let local = f.get_untracked().local;
                    let name = folder_name(&local);
                    nav_row(cx, Page::Folder(local.clone()))
                        .child(icon("folder", 17.0))
                        .child(nav_label(name))
                        .child(status_dot(move || info(cx, &local).status))
                },
            ))),
        )
        .child(
            view()
                .px(px(10.0))
                .py(px(8.0))
                .child(nav_row(cx, Page::Settings).child(icon("settings", 17.0)).child(nav_label("设置"))),
        )
        .child(view().h(px(1.0)).flex_shrink_0().bg(move || theme().sidebar_border))
        // Always in sight: how the sync is doing, and the way to stop it.
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .pl(px(16.0))
                .pr(px(12.0))
                .h(px(56.0))
                .flex_shrink_0()
                .child(status_dot(move || cx.total.get().status))
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(1.0))
                        .child(
                            text(move || with_count(&cx.total.get()))
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .truncate(),
                        )
                        .child(
                            text(move || host(&cx.saved.get().server)).text_size(px(11.0)).truncate().text_color(muted),
                        ),
                )
                .child(
                    when(move || cx.paused.get(), move || icon_button("play", "继续同步", move || cx.toggle_pause()))
                        .otherwise(move || icon_button("pause", "暂停同步", move || cx.toggle_pause())),
                ),
        )
}

/// Conflicts and errors among the recent activity.
fn attention(cx: Ctx) -> usize {
    cx.rows.get().iter().filter(|r| r.group == Group::Attention).count()
}

/// A status with how far it is: `正在同步 21/96`.
fn with_count(i: &Info) -> String {
    match &i.doing {
        Some(d) if !d.count.is_empty() => format!("{} {}", i.status.label(), d.count),
        _ => i.status.label().to_string(),
    }
}

/// When a folder (or all) last was in step, or that it never was so far.
fn last_sync(i: &Info) -> String {
    if i.status == Status::Syncing && i.last == "还没有" {
        "第一次同步，还没完成".into()
    } else {
        format!("上次同步：{}", i.last)
    }
}

/// What the running passes are at, a card per folder: the file, how much of
/// it and of everything is done. `only` is the one folder to show.
fn doing_cards(cx: Ctx, only: Option<String>) -> impl IntoElement {
    let named = only.is_none();
    let items = move || {
        let mut all: Vec<(String, Doing)> =
            cx.infos.get().into_iter().filter_map(|i| Some((i.local, i.doing?))).collect();
        match &only {
            Some(local) => all.retain(|(l, _)| l == local),
            // Every folder looks for changes now and then: no news.
            None => all.retain(|(_, d)| !d.path.is_empty()),
        }
        all
    };
    view().gap(px(12.0)).child(each(items, |(l, _): &(String, Doing)| l.clone(), move |d, _| {
        let folder = folder_name(&d.get_untracked().0);
        let doing = move || d.get().1;
        let has_file = move || !doing().path.is_empty();
        card()
            .p(px(16.0))
            .gap(px(10.0))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(svg(move || icon_src(doing().glyph)).w(px(15.0)).h(px(15.0)).flex_shrink_0().text_color(move || theme().primary))
                    .child(
                        text(move || if named { format!("{} · {folder}", doing().verb) } else { doing().verb.to_string() })
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .flex_1()
                            .truncate()
                            .text_color(move || theme().primary),
                    ),
            )
            .child(when(has_file, move || {
                view()
                    .gap(px(10.0))
                    .child(
                        view()
                            .gap(px(2.0))
                            .child(
                                text(move || doing().path.rsplit('/').next().unwrap_or("").to_string())
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .truncate(),
                            )
                            .child(when(move || doing().path.contains('/'), move || {
                                hint(move || doing().path.rsplit_once('/').map(|(dir, _)| dir.to_string()).unwrap_or_default())
                                    .truncate()
                            })),
                    )
                    .child(bar(move || doing().part))
                    .child(
                        view()
                            .gap(px(2.0))
                            .child(text(move || doing().amount).text_size(px(13.0)))
                            .child(when(move || !doing().overall.is_empty(), move || hint(move || doing().overall))),
                    )
            }))
    }))
}

fn host(server: &str) -> String {
    server.split_once("://").map(|(_, h)| h).unwrap_or(server).trim_end_matches('/').to_string()
}

fn info(cx: Ctx, local: &str) -> Info {
    cx.infos.get().into_iter().find(|i| i.local == local).unwrap_or_default()
}

// ---- pages ----

/// A page: its title in the window's top bar, its content scrolling under
/// it, in a column that stays readable in a wide window.
fn page(title: impl IntoReactive<SharedString>, content: impl IntoElement) -> impl IntoElement {
    view()
        .flex_1()
        .child(title_bar().child(
            view().h(px(BAR)).flex_1().justify_center().px(px(28.0)).child(
                text(title).text_size(px(16.0)).font_weight(FontWeight::SEMIBOLD).truncate(),
            ),
        ))
        .child(
            scroll().flex_1().child(
                view().px(px(28.0)).pt(px(8.0)).pb(px(28.0)).w_full().max_w(px(880.0)).gap(px(24.0)).child(content),
            ),
        )
}

fn overview(cx: Ctx) -> impl IntoElement {
    let status = move || cx.total.get().status;
    let tile = move |glyph: &'static str, label: &'static str, value: Box<dyn Fn() -> String>| {
        card()
            .flex_1()
            .min_w(px(0.0))
            .px(px(16.0))
            .py(px(14.0))
            .gap(px(6.0))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(icon(glyph, 14.0).text_color(muted))
                    .child(text(label).text_size(px(12.0)).text_color(muted)),
            )
            .child(text(value).text_size(px(20.0)).font_weight(FontWeight::SEMIBOLD).truncate())
    };
    page(
        "概览",
        view()
            .gap(px(24.0))
            .child(
                view()
                    .gap(px(12.0))
                    .child(
                        card()
                            .flex_row()
                            .items_center()
                            .gap(px(16.0))
                            .p(px(20.0))
                            .child(status_badge(status, 48.0))
                            .child(
                                view()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .gap(px(3.0))
                                    .child(
                                        text(move || match status() {
                                            Status::Idle => "所有文件都已同步",
                                            s => s.label(),
                                        })
                                        .text_size(px(18.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .truncate(),
                                    )
                                    .child(hint(move || match status() {
                                        Status::Paused => "继续之前，两边的改动都不会同步".to_string(),
                                        Status::Offline => "会自动重试，本机的改动连上后再上传".to_string(),
                                        _ => last_sync(&cx.total.get()),
                                    })),
                            )
                            .child(
                                when(move || cx.paused.get(), move || {
                                    button(Kind::Primary, "play", "继续同步", move || cx.toggle_pause())
                                })
                                .otherwise(move || {
                                    button(Kind::Primary, "refresh", "立即同步", move || cx.sync_now())
                                }),
                            ),
                    )
                    .child(doing_cards(cx, None))
                    .child(banner(move || cx.total.get().problem))
                    .child(
                        view()
                            .flex_row()
                            .gap(px(12.0))
                            .child(tile("file", "文件", Box::new(move || thousands(cx.total.get().files))))
                            .child(tile("folder", "文件夹", Box::new(move || cx.folders().len().to_string())))
                            .child(tile("alert", "需要留意", Box::new(move || attention(cx).to_string()))),
                    ),
            )
            .child(
                view()
                    .gap(px(10.0))
                    .child(heading("文件夹", "打开网页版", "open", move || cx.open_web()))
                    .child(card().child(each(
                        move || cx.folders(),
                        |f: &config::Folder| f.local.clone(),
                        move |f, i| folder_row(cx, f.get_untracked(), move || i.get() > 0),
                    ))),
            )
            .child(
                view()
                    .gap(px(10.0))
                    .child(heading("最近活动", "查看全部", "next", move || cx.go(Page::Activity)))
                    .child(rows_card(cx, move || cx.rows.get().into_iter().take(6).collect(), true)),
            ),
    )
}

/// A section's title with a link at its right.
fn heading(title: &'static str, link: &'static str, glyph: &'static str, on_press: impl Fn() + 'static) -> impl IntoElement {
    view().flex_row().items_center().child(section(title)).child(view().flex_1()).child(
        view()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .cursor_pointer()
            .hover(|s| s.opacity(0.7))
            .text_color(move || theme().primary)
            .on_press(on_press)
            .child(text(link).text_size(px(13.0)).font_weight(FontWeight::MEDIUM))
            .child(icon(glyph, 13.0)),
    )
}

fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn folder_row(cx: Ctx, f: config::Folder, below: impl Fn() -> bool + 'static) -> impl IntoElement {
    let (target, opened, state) = (f.local.clone(), f.local.clone(), f.local.clone());
    view().child(when(below, divider)).child(
        view()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .px(px(16.0))
            .py(px(12.0))
            .cursor_pointer()
            .hover(|s| s.opacity(0.8))
            .on_press(move || cx.go(Page::Folder(target.clone())))
            .child(tinted("folder", || theme().primary))
            .child(
                view()
                    .flex_1()
                    .min_w(px(0.0))
                    .gap(px(2.0))
                    .child(text(folder_name(&f.local)).text_size(px(13.0)).font_weight(FontWeight::MEDIUM).truncate())
                    // The server side first: a long local path is the part cut off.
                    .child(
                        text(format!("{} ⇄ {}", server_side(&f.remote), f.local))
                            .text_size(px(12.0))
                            .truncate()
                            .text_color(muted),
                    ),
            )
            .child(status_pill(move || info(cx, &state)))
            .child(icon_button("open", "在资源管理器中打开", move || open_folder(opened.clone()))),
    )
}

/// An icon on a tinted square.
fn tinted(glyph: &'static str, color: impl Fn() -> AdaptiveColor + Copy + 'static) -> impl IntoElement {
    view()
        .w(px(32.0))
        .h(px(32.0))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded(px(8.0))
        .bg(move || color().opacity(0.11))
        .child(icon(glyph, 16.0).text_color(color))
}

fn status_pill(info: impl Fn() -> Info + Clone + 'static) -> impl IntoElement {
    let label = info.clone();
    view()
        .flex_row()
        .items_center()
        .flex_shrink_0()
        .gap(px(6.0))
        .child(status_dot(move || info().status))
        .child(text(move || with_count(&label())).text_size(px(12.0)).text_color(muted))
}

/// Activity in a card; `named` adds each row's folder.
fn rows_card(cx: Ctx, rows: impl Fn() -> Vec<Row> + Clone + 'static, named: bool) -> impl IntoElement {
    let none = rows.clone();
    card()
        .child(when(move || none().is_empty(), || {
            view()
                .items_center()
                .gap(px(8.0))
                .py(px(36.0))
                .child(icon("clock", 22.0).text_color(muted))
                .child(hint("还没有活动。文件有上传、下载或删除时会显示在这里。"))
        }))
        .child(each(
            rows,
            |r: &Row| r.key.clone(),
            move |r, i| view().child(when(move || i.get() > 0, divider)).child(activity_row(cx, r, named)),
        ))
}

fn activity_row(cx: Ctx, r: ReadSignal<Row>, named: bool) -> impl IntoElement {
    let row = r.get_untracked();
    let (glyph, color): (_, fn() -> AdaptiveColor) = match row.group {
        Group::Up => ("up", || theme().primary),
        Group::Down => ("down", || named_success()),
        Group::Deleted => ("trash", muted),
        Group::Attention => ("alert", || theme().destructive),
        Group::Other if row.verb == "已跳过" => ("skip", muted),
        Group::Other => ("check", named_success),
    };
    let (dir, name) = row.path.rsplit_once('/').unwrap_or(("", &row.path));
    // Where it is: its folder here (when the list mixes them) and the path in it.
    let mut place: Vec<&str> = Vec::new();
    let folder = folder_name(&row.local);
    if named && cx.saved.get_untracked().folders.len() > 1 {
        place.push(&folder);
    }
    if !dir.is_empty() {
        place.push(dir);
    }
    let mut line = row.verb.to_string();
    if !place.is_empty() {
        line = format!("{line} · {}", place.join("/"));
    }
    if !row.detail.is_empty() {
        line = format!("{line} · {}", row.detail);
    }
    view()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .px(px(16.0))
        .py(px(10.0))
        .child(tinted(glyph, color))
        .child(
            view()
                .flex_1()
                .min_w(px(0.0))
                .gap(px(2.0))
                .child(text(name.to_string()).text_size(px(13.0)).font_weight(FontWeight::MEDIUM).truncate())
                .child(text(line).text_size(px(12.0)).truncate().text_color(muted)),
        )
        .child(text(move || r.get().time).text_size(px(12.0)).flex_shrink_0().text_color(muted))
}

fn named_success() -> AdaptiveColor {
    named("success")
}

fn activity(cx: Ctx) -> impl IntoElement {
    let filter = signal(None::<Group>);
    let choice = move |label: &'static str, g: Option<Group>| {
        segment(label, move || filter.get() == g, move || filter.set(g))
    };
    page(
        "活动",
        view()
            .gap(px(14.0))
            .child(
                view().flex_row().child(
                    segments()
                        .child(choice("全部", None))
                        .child(choice("上传", Some(Group::Up)))
                        .child(choice("下载", Some(Group::Down)))
                        .child(choice("删除", Some(Group::Deleted)))
                        .child(choice("需要留意", Some(Group::Attention))),
                ),
            )
            .child(rows_card(
                cx,
                move || {
                    let f = filter.get();
                    cx.rows.get().into_iter().filter(|r| f.is_none_or(|g| r.group == g)).take(100).collect()
                },
                true,
            )),
    )
}

fn folder(cx: Ctx, local: String) -> impl IntoElement {
    let remote = {
        let local = local.clone();
        move || cx.folders().into_iter().find(|f| f.local == local).map(|f| f.remote).unwrap_or_default()
    };
    let state = {
        let local = local.clone();
        computed(move || info(cx, &local))
    };
    let foreign = cloud::foreign(std::path::Path::new(&local));
    let asking = signal(false);
    let (opened, removed, mine) = (local.clone(), local.clone(), local.clone());
    let pair = move |glyph: &'static str, label: &'static str, value: Box<dyn Fn() -> String>| {
        view()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .px(px(16.0))
            .py(px(11.0))
            .child(icon(glyph, 15.0).text_color(muted))
            .child(text(label).text_size(px(13.0)).w(px(72.0)).flex_shrink_0().text_color(muted))
            .child(text(value).text_size(px(13.0)).flex_1().number_of_lines(2))
    };
    let (path, busy) = (local.clone(), local.clone());
    page(
        folder_name(&local),
        view()
            .gap(px(24.0))
            .child(
                view()
                    .gap(px(12.0))
                    .child(
                        card()
                            .flex_row()
                            .items_center()
                            .gap(px(16.0))
                            .p(px(20.0))
                            .child(status_badge(move || state.get().status, 48.0))
                            .child(
                                view()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .gap(px(3.0))
                                    .child(
                                        text(move || state.get().status.label())
                                            .text_size(px(18.0))
                                            .font_weight(FontWeight::SEMIBOLD),
                                    )
                                    .child(hint(move || {
                                        let s = state.get();
                                        format!("已同步 {} 个文件 · {}", thousands(s.files), last_sync(&s))
                                    })),
                            )
                            .child(button(Kind::Primary, "open", "打开文件夹", move || open_folder(opened.clone()))),
                    )
                    .child(doing_cards(cx, Some(busy)))
                    .child(banner(move || state.get().problem))
                    .child(banner(move || cx.error.get())),
            )
            .child(
                view().gap(px(10.0)).child(section("同步位置")).child(
                    card()
                        .child(pair("folder", "本机", Box::new(move || path.clone())))
                        .child(divider())
                        .child(pair("server", "服务器", Box::new(move || {
                            let r = remote();
                            if !r.is_empty() {
                                format!("/{r}")
                            } else if cx.folders().len() > 1 {
                                "整个服务器（其他文件夹的目录除外）".to_string()
                            } else {
                                "整个服务器".to_string()
                            }
                        })))
                        .when_some(foreign, |v, other| {
                            v.child(divider()).child(pair(
                                "down",
                                "下载方式",
                                Box::new(move || format!("在 {other} 里：完整同步，不按需下载")),
                            ))
                        }),
                ),
            )
            .child(view().gap(px(10.0)).child(section("最近活动")).child(rows_card(
                cx,
                move || cx.rows.get().into_iter().filter(|r| r.local == mine).take(20).collect(),
                false,
            )))
            .child(
                view().gap(px(10.0)).child(section("停止同步")).child(
                    when(move || cx.folders().len() > 1, move || {
                        let removed = removed.clone();
                        confirm_card(
                            "移除后不再同步。已下载的文件留在原处，没下载的占位符会从本机去掉，服务器上的文件不受影响。",
                            "移除这个文件夹",
                            asking,
                            cx.busy,
                            move || cx.remove_folder(&removed),
                        )
                    })
                    .otherwise(|| {
                        card().px(px(16.0)).py(px(14.0)).child(hint(
                            "这是唯一在同步的文件夹，不能移除。要完全停止同步，到“设置”里断开此电脑。",
                        ))
                    }),
                ),
            ),
    )
}

/// What an action does and its button, which asks once more before acting.
fn confirm_card(
    about: &'static str,
    label: &'static str,
    asking: Signal<bool>,
    busy: Signal<bool>,
    act: impl Fn() + Clone + 'static,
) -> impl IntoElement {
    card()
        .flex_row()
        .items_center()
        .gap(px(16.0))
        .px(px(16.0))
        .py(px(14.0))
        .child(view().flex_1().child(hint(about)))
        .child(
            when(move || asking.get(), move || {
                let act = act.clone();
                view()
                    .flex_row()
                    .flex_shrink_0()
                    .gap(px(8.0))
                    .child(button(Kind::Secondary, "", "取消", move || asking.set(false)))
                    .child(button(
                        Kind::Danger,
                        "",
                        move || SharedString::from(if busy.get() { "处理中…" } else { "确定" }),
                        act,
                    ))
            })
            .otherwise(move || button(Kind::Danger, "", label, move || asking.set(true))),
        )
}

fn add(cx: Ctx) -> impl IntoElement {
    page(
        "添加文件夹",
        view()
            .gap(px(16.0))
            .child(folder_picker(cx))
            .child(banner(move || cx.error.get()))
            .child(
                view()
                    .flex_row()
                    .gap(px(8.0))
                    .child(button(
                        Kind::Primary,
                        "",
                        move || SharedString::from(if cx.busy.get() { "正在添加…" } else { "添加并开始同步" }),
                        move || cx.add_folder(),
                    ))
                    .child(button(Kind::Secondary, "", "取消", move || cx.go(Page::Overview))),
            ),
    )
}

fn settings(cx: Ctx) -> impl IntoElement {
    let asking = signal(false);
    view()
        .flex_1()
        .child(page(
            "设置",
            view()
                .gap(px(24.0))
                .child(banner(move || cx.error.get()))
                .child(group(
                    "连接",
                    "",
                    card()
                        .p(px(16.0))
                        .gap(px(14.0))
                        .child(field("服务器地址", text_input(cx.server, "https://drive.example.com", false)))
                        .child(field("访问令牌", text_input(cx.token, "在服务器上运行 tide-server token 查看", true))),
                ))
                .child(group(
                    "同步",
                    "",
                    card().child(switch_row(
                        "按需下载文件",
                        "文件先以占位符出现，打开时才下载。在资源管理器里右键可选“始终保留在此设备上”或“释放空间”。",
                        cx.on_demand,
                        move || cx.on_demand.set(!cx.on_demand.get_untracked()),
                    )),
                ))
                .child(group(
                    "窗口和启动",
                    "",
                    card()
                        .child(switch_row(
                            "最小化到系统托盘",
                            "最小化时隐藏窗口，点托盘图标再打开。关闭窗口同样留在托盘里继续同步。",
                            cx.to_tray,
                            move || cx.toggle_tray(),
                        ))
                        .child(divider())
                        .child(switch_row(
                            "开机自动启动",
                            "登录 Windows 后在托盘里开始同步，不弹出窗口。",
                            cx.autostart,
                            move || cx.toggle_autostart(),
                        )),
                ))
                .child(banner(move || cx.autostart_error.get()))
                .child(group(
                    "断开",
                    "",
                    confirm_card(
                        "停止同步并忘记令牌。服务器上的文件不受影响；没下载的占位符会从本机移除，已下载的文件保留。",
                        "断开此电脑",
                        asking,
                        cx.busy,
                        move || cx.disconnect(),
                    ),
                )),
        ))
        // Shown while the connection or the download mode was changed: these
        // restart the sync, so they wait for a press.
        .child(when(move || cx.dirty() || cx.busy.get(), move || {
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .px(px(28.0))
                .h(px(60.0))
                .flex_shrink_0()
                .border_t_1()
                .border_color(move || theme().border)
                .child(view().flex_1().child(hint("有更改还没保存，保存后会重新连接")))
                .child(button(Kind::Secondary, "", "放弃", move || cx.reset_form()))
                .child(button(
                    Kind::Primary,
                    "",
                    move || SharedString::from(if cx.busy.get() { "正在连接…" } else { "保存" }),
                    move || cx.save_settings(),
                ))
        }))
}

/// The first run: what Tide is on the left, the connection on the right.
/// A server already known (an earlier connection, or a build for one server)
/// is shown by name; only the token has to be typed.
fn setup(cx: Ctx) -> impl IntoElement {
    let other = signal(cx.server.get_untracked().is_empty());
    let point = |glyph: &'static str, title: &'static str, about: &'static str| {
        view()
            .flex_row()
            .gap(px(12.0))
            .child(tinted(glyph, || theme().primary))
            .child(
                view()
                    .flex_1()
                    .gap(px(2.0))
                    .child(text(title).text_size(px(13.0)).font_weight(FontWeight::SEMIBOLD))
                    .child(hint(about)),
            )
    };
    view()
        .flex_1()
        .flex_row()
        .child(
            side().child(brand()).child(
                view()
                    .px(px(18.0))
                    .pt(px(20.0))
                    .gap(px(20.0))
                    .child(point("refresh", "自动双向同步", "哪边改了都会同步到另一边，只传改动的部分"))
                    .child(point("down", "按需下载", "文件先以占位符出现，打开时才下载"))
                    .child(point("clock", "找得回来", "服务器保留历史版本，删掉的文件进回收站")),
            ),
        )
        .child(
            view().flex_1().min_w(px(0.0)).child(page(
                "连接到服务器",
                view()
                    .gap(px(24.0))
                    .child(group(
                        "服务器",
                        "",
                        card()
                            .p(px(16.0))
                            .gap(px(14.0))
                            .child(when(move || other.get(), move || {
                                field("服务器地址", text_input(cx.server, "https://drive.example.com", false))
                            })
                            .otherwise(move || {
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(12.0))
                                    .child(tinted("server", || theme().primary))
                                    .child(
                                        text(move || host(&cx.server.get()))
                                            .text_size(px(14.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .truncate()
                                            .flex_1(),
                                    )
                                    .child(button(Kind::Secondary, "", "换服务器", move || other.set(true)))
                            }))
                            .child(field("访问令牌", text_input(cx.token, "在服务器上运行 tide-server token 查看", true)))
                            .child(hint("填你自己部署的 Tide 服务器。在服务器上运行 tide-server token 可以看到令牌，它相当于密码，每台电脑只要填一次。")),
                    ))
                    .child(group("第一个同步的文件夹", "以后可以再添加别的文件夹", folder_picker(cx)))
                    .child(banner(move || cx.error.get()))
                    .child(view().flex_row().child(button(
                        Kind::Primary,
                        "",
                        move || SharedString::from(if cx.busy.get() { "正在连接…" } else { "连接并开始同步" }),
                        move || cx.connect(),
                    ))),
            )),
        )
}

fn human_size(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[i]) }
}

/// Picks a server directory (typed, or browsed on the server) and the local
/// folder it syncs with.
fn folder_picker(cx: Ctx) -> impl IntoElement {
    let browsing = signal(false);
    let dir = signal(String::new());
    let dirs = signal(Vec::<ServerDir>::new());
    let loading = signal(false);
    let load = move |d: String| {
        if loading.get_untracked() {
            return;
        }
        loading.set(true);
        let s = config::clean_server(&cx.server.get_untracked());
        let t = cx.token.get_untracked().trim().to_string();
        spawn(async move {
            let got = blocking(move || Api::new(&s?, &t).folders(&d).map(|v| (d, v)).map_err(|e| format!("{e:#}")))
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            loading.set(false);
            match got {
                Ok((d, v)) => {
                    dir.set(d);
                    dirs.set(v);
                    browsing.set(true);
                    cx.error.set(String::new());
                }
                Err(e) => cx.error.set(format!("读不到服务器上的目录：{e}")),
            }
        });
    };
    let browser = move || {
        view()
            .rounded(px(8.0))
            .border_1()
            .border_color(move || theme().border)
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .p(px(8.0))
                    .child(when(move || !dir.get().is_empty(), move || {
                        icon_button("back", "上一级", move || {
                            let d = dir.get_untracked();
                            load(d.rsplit_once('/').map(|(up, _)| up.to_string()).unwrap_or_default());
                        })
                    }))
                    .child(
                        text(move || {
                            let d = dir.get();
                            if d.is_empty() { "整个服务器".to_string() } else { format!("/{d}") }
                        })
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .truncate()
                        .flex_1()
                        .pl(px(6.0)),
                    )
                    .child(button(Kind::Secondary, "", "收起", move || browsing.set(false)))
                    .child(button(Kind::Primary, "", "选这个", move || {
                        cx.remote.set(dir.get_untracked());
                        browsing.set(false);
                    })),
            )
            .child(divider())
            .child(when(move || dirs.get().is_empty(), || view().p(px(14.0)).child(hint("这里没有子文件夹"))))
            .child(each(
                move || dirs.get(),
                |d: &ServerDir| d.name.clone(),
                move |r, _| {
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .px(px(14.0))
                        .py(px(9.0))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme().secondary))
                        .on_press(move || {
                            let d = dir.get_untracked();
                            let n = r.get_untracked().name;
                            load(if d.is_empty() { n } else { format!("{d}/{n}") });
                        })
                        .child(icon("folder", 15.0).text_color(move || theme().primary))
                        .child(text(move || r.get().name).text_size(px(13.0)).truncate().flex_1())
                        .child(
                            text(move || {
                                let d = r.get();
                                format!("{} 个文件 · {}", d.files, human_size(d.size))
                            })
                            .text_size(px(12.0))
                            .flex_shrink_0()
                            .text_color(muted),
                        )
                        .child(icon("next", 13.0).text_color(muted))
                },
            ))
    };
    // false: a local folder goes up to the server; true: a server folder
    // comes down.
    let down = signal(false);
    let choice = move |label: &'static str, v: bool| {
        segment(label, move || down.get() == v, move || {
            down.set(v);
            browsing.set(false);
        })
        .flex_1()
    };
    let remote_field = move |label: &'static str| {
        field(
            label,
            view()
                .flex_row()
                .gap(px(8.0))
                .items_center()
                .child(view().flex_1().child(text_input(cx.remote, "留空 = 整个服务器", false)))
                .child(button(
                    Kind::Secondary,
                    "",
                    move || SharedString::from(if loading.get() { "读取中…" } else { "浏览…" }),
                    move || load(config::clean_remote(&cx.remote.get_untracked()).unwrap_or_default()),
                )),
        )
    };
    let local_field = move |label: &'static str| {
        field(
            label,
            view()
                .flex_row()
                .gap(px(8.0))
                .items_center()
                .child(view().flex_1().child(text_input(cx.local, r"D:\Tide", false)))
                .child(button(Kind::Secondary, "", "选择…", move || cx.pick_local())),
        )
    };
    card()
        .p(px(16.0))
        .gap(px(16.0))
        .child(segments().child(choice("同步本机的文件夹", false)).child(choice("下载服务器上的文件夹", true)))
        .child(
            when(move || down.get(), move || {
                view()
                    .gap(px(14.0))
                    .child(remote_field("服务器上的文件夹"))
                    .child(when(move || browsing.get(), browser))
                    .child(local_field("下载到本机的位置"))
                    .child(hint("服务器上这个文件夹里的文件会同步到本机这个位置，之后两边自动同步。本机文件夹不存在会自动创建。"))
            })
            .otherwise(move || {
                view()
                    .gap(px(14.0))
                    .child(local_field("本机的文件夹"))
                    .child(remote_field("放到服务器上的位置"))
                    .child(when(move || browsing.get(), browser))
                    .child(hint("这个文件夹里的文件会上传到服务器上的这个位置，之后两边自动同步。添加时，服务器位置默认用文件夹的名字。OneDrive 里的文件夹也可以选（完整同步，不按需下载）。"))
            }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_grouped() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(1234567), "1,234,567");
    }

    #[test]
    fn a_server_shows_as_its_host() {
        assert_eq!(host("https://drive.example.com/"), "drive.example.com");
        assert_eq!(host("drive.example.com"), "drive.example.com");
    }
}
