//! SQL running shared by the chat and terminal tabs: risk checks, result grids, transaction state,
//! connect-and-retry, result actions and the history picker. OWNER: data agent.
use dbviewer_core::copy::CopyFormat;
use dbviewer_core::{ConnColor, Driver, QueryHistory, QueryResult, TableRef, sqltext};
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::{ActiveTheme as _, WindowExt as _, v_flex};

use crate::console_model::{ResultEntry, simple_select};
use crate::data_ui;
use crate::grid::{DataGrid, GridEvent};
use crate::shell_workspace::{self, WsEvent};
use crate::state;
use crate::theme::u;
use crate::views::ViewEvent;

/// A tab that runs SQL in its own session (the session id is the tab id).
pub trait SqlTab: EventEmitter<ViewEvent> + Sized + 'static {
    fn conn_id(&self) -> &str;
    fn tx_state(&mut self) -> &mut TxState;
    /// A query of this tab is running (a reopened tab's transaction check then waits for it).
    fn sql_busy(&self) -> bool;
    /// A result grid's selection changed: `text` is its totals line for the status bar.
    fn grid_selection(&mut self, text: Option<SharedString>, cx: &mut Context<Self>);
}

/// Whether the tab's session holds an uncommitted transaction.
#[derive(Default)]
pub struct TxState {
    pub open: bool,
    idle: Option<Task<()>>,
}

pub fn set_tx_open<V: SqlTab>(this: &mut V, open: bool, cx: &mut Context<V>) {
    // the core drops a session after 30 idle minutes, which rolls the transaction back
    let idle = open.then(|| {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_secs(30 * 60)).await;
            this.update(cx, |this, cx| set_tx_open(this, false, cx)).ok();
        })
    });
    let tx = this.tx_state();
    tx.open = open;
    tx.idle = idle;
    cx.notify();
}

/// Reads the session's transaction state once (a project switch keeps sessions) and clears it
/// when the connection reconnects or closes. Keep the returned subscription.
pub fn watch_session<V: SqlTab>(session: String, cx: &mut Context<V>) -> Subscription {
    let tx = state::run(cx, move |core| core.session_in_transaction(&session));
    cx.spawn(async move |this, cx| {
        let open = tx.await;
        this.update(cx, |this, cx| {
            if open && !this.sql_busy() {
                set_tx_open(this, true, cx);
            }
        })
        .ok();
    })
    .detach();
    // a reconnect, database switch or disconnect closes the session; "connecting" alone does not
    cx.subscribe(&shell_workspace::ws(cx), |this: &mut V, ws, ev: &WsEvent, cx| {
        if let WsEvent::StatusChanged(id) = ev
            && *id == this.conn_id()
            && !ws.read(cx).is_connecting(id)
        {
            set_tx_open(this, false, cx);
        }
    })
}

/// Why a statement needs confirmation (writes on red connections, UPDATE/DELETE without WHERE).
pub fn risk_message(driver: Driver, color: ConnColor, conn_name: &str, sql: &str) -> Option<String> {
    let stmts = sqltext::split_statements(driver, sql);
    let writes = stmts.iter().any(|s| s.writes);
    let no_where: Vec<_> = stmts.iter().filter(|s| s.no_where).map(|s| s.kind.to_uppercase()).collect();
    let red = color == ConnColor::Red;
    if !no_where.is_empty() {
        Some(format!("{} without WHERE changes every row of the table.{}", no_where.join(" / "), if red { " This is a production connection." } else { "" }))
    } else if writes && red {
        Some(format!("This writes to “{conn_name}”, a production (red) connection."))
    } else {
        None
    }
}

/// The SQL changes the schema: the completion index and the sidebar need a reload after it.
pub fn is_ddl(driver: Driver, sql: &str) -> bool {
    sqltext::split_statements(driver, sql).iter().any(|s| matches!(s.kind.as_str(), "create" | "alter" | "drop" | "rename" | "truncate" | "comment"))
}

/// Errors that need a password, not a SQL fix ("connection … needs a password"). Raised before
/// any statement is sent, so the run has no results.
pub fn is_password_error(msg: &str) -> bool {
    msg.contains("needs a password") || msg.contains("password of") && msg.contains("is not saved")
}

/// Wraps query results in entries: read-only grids for result sets. `compact`: the tiny find box
/// of inline grids instead of the full find bar.
pub fn make_entries<V: SqlTab>(results: Vec<QueryResult>, conn_id: &str, driver: Driver, compact: bool, window: &mut Window, cx: &mut Context<V>) -> Vec<ResultEntry> {
    let mut out = Vec::new();
    for r in results {
        let (grid, sub) = if r.has_result_set && r.error.is_empty() {
            let conn = conn_id.to_string();
            let g = cx.new(DataGrid::new);
            let (cols, rows, source) = (r.columns.clone(), r.rows.clone(), r.source.clone());
            g.update(cx, |g, cx| {
                g.set_source(source, driver);
                g.set_console_conn(Some(conn), driver);
                g.set_client_sort(true);
                g.set_compact_find(compact);
                g.set_result(&cols, rows, false, cx);
                g.set_editable(false, cx);
            });
            let sub = cx.subscribe_in(&g, window, |this: &mut V, grid, ev: &GridEvent, _window, cx| match ev {
                GridEvent::Navigate { table, where_clause } => {
                    cx.emit(ViewEvent::OpenTableFiltered { table: table.clone(), where_clause: where_clause.clone(), order_by: String::new() })
                }
                GridEvent::SelectionChanged => {
                    let text = grid.read(cx).stats().text();
                    this.grid_selection(text, cx);
                }
                _ => {}
            });
            (Some(g), Some(sub))
        } else {
            (None, None)
        };
        out.push(ResultEntry { result: r, grid, _sub: sub });
    }
    out
}

/// "Open in tab": a plain single-table SELECT opens the table (with its WHERE / ORDER BY),
/// anything else opens the result full-tab.
pub fn open_result_event(conn_id: &str, schema: &str, result: &QueryResult, sql: String) -> ViewEvent {
    if let Some((table, tschema, where_clause, order_by)) = simple_select(&sql) {
        let tschema = if tschema.is_empty() { result.source.as_ref().map(|t| t.schema.clone()).unwrap_or_else(|| schema.to_string()) } else { tschema };
        let table = TableRef { conn_id: conn_id.to_string(), schema: tschema, table };
        return ViewEvent::OpenTableFiltered { table, where_clause, order_by };
    }
    ViewEvent::OpenResult { conn_id: conn_id.to_string(), schema: schema.to_string(), sql, result: Box::new(result.clone()) }
}

pub fn export_result(conn_id: &str, schema: &str, sql: String, result: &QueryResult, window: &mut Window, cx: &mut App) {
    let columns = result.columns.iter().map(|c| c.name.clone()).collect();
    crate::data_dialogs::open_export_dialog(
        crate::data_dialogs::ExportSource { conn_id: conn_id.to_string(), schema: schema.to_string(), page: None, sql, columns, name: "query".into() },
        window,
        cx,
    );
}

pub fn copy_result(result: &QueryResult, format: CopyFormat, window: &mut Window, cx: &mut App) {
    let null = crate::grid::null_text(cx);
    let cols: Vec<String> = result.columns.iter().map(|c| c.name.clone()).collect();
    let text = dbviewer_core::copy::render(format, &cols, &result.rows, true, &null);
    let note = crate::grid::copied_note(result.rows.iter().flatten());
    cx.write_to_clipboard(ClipboardItem::new_string(text));
    window.push_notification(note.unwrap_or_else(|| "Copied".into()), cx);
}

/// Asks for the database password and connects, then calls `then` with the outcome. The failed
/// run never reached the server (it needs the password to connect at all).
pub fn connect_and_retry<V: 'static>(
    conn_id: String,
    window: &mut Window,
    cx: &mut Context<V>,
    then: impl Fn(&mut V, Result<(), String>, &mut Window, &mut Context<V>) + 'static,
) {
    let weak = cx.entity().downgrade();
    let then = std::rc::Rc::new(then);
    // Enter and the Connect button both submit the prompt: connect and run once
    let fired = std::rc::Rc::new(std::cell::Cell::new(false));
    crate::shell_dialogs::prompt_password(window, cx, "Connect", "Database password (leave empty if none)", move |pw, window, cx| {
        if fired.replace(true) {
            return;
        }
        let conn_id = conn_id.clone();
        let task = state::call(cx, move |core| core.connect(&conn_id, Some(pw)));
        let (weak, then) = (weak.clone(), then.clone());
        window
            .spawn(cx, async move |cx| {
                let res = task.await.map(|_| ()).map_err(|e| e.message);
                cx.update(|window, cx| weak.update(cx, |this, cx| then(this, res, window, cx)).ok()).ok();
            })
            .detach();
    });
}

/// Loads the connection's query history and opens the picker; `on_pick` gets the chosen SQL.
pub fn open_history(conn_id: String, window: &mut Window, cx: &mut App, on_pick: impl Fn(String, &mut Window, &mut App) + 'static) {
    let task = state::run(cx, move |core| core.history(&conn_id, "", 200));
    window
        .spawn(cx, async move |cx| {
            let Ok(items) = task.await else { return };
            cx.update(|window, cx| open_history_dialog(items, on_pick, window, cx)).ok();
        })
        .detach();
}

fn open_history_dialog(items: Vec<QueryHistory>, on_pick: impl Fn(String, &mut Window, &mut App) + 'static, window: &mut Window, cx: &mut App) {
    let items = std::rc::Rc::new(items);
    let on_pick = std::rc::Rc::new(on_pick);
    window.open_dialog(cx, move |d, _, cx| {
        let theme = cx.theme();
        let hover = theme.list_hover;
        let mono = theme.mono_font_family.clone();
        let rows = items.iter().enumerate().map(|(i, h)| {
            let sql = h.sql.clone();
            let on_pick = on_pick.clone();
            v_flex()
                .id(("hist", i))
                .px_3()
                .py_2()
                .gap_1()
                .border_b_1()
                .border_color(theme.border)
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .child(div().font_family(mono.clone()).text_size(u(13.)).line_clamp(3).child(h.sql.clone()))
                .child(
                    div()
                        .text_size(u(12.))
                        .text_color(if h.error.is_empty() { theme.muted_foreground } else { theme.red_light })
                        .child(if h.error.is_empty() {
                            format!("{} · {} · {}", h.ran_at, data_ui::plural(h.row_count.max(0), "row", "rows"), data_ui::fmt_ms(h.duration_ms))
                        } else {
                            format!("{} · {}", h.ran_at, h.error.lines().next().unwrap_or(""))
                        }),
                )
                .on_click(move |_, window, cx| {
                    window.close_dialog(cx);
                    on_pick(sql.clone(), window, cx);
                })
        });
        d.title("Query history").w(px(760.)).child(
            v_flex()
                .id("hist-list")
                .h(u(460.))
                .overflow_y_scroll()
                .rounded(u(6.))
                .border_1()
                .border_color(theme.border)
                .when(items.is_empty(), |el| el.child(div().p_3().child(data_ui::muted("No queries yet.", cx))))
                .children(rows),
        )
    });
}

/// Warning pill while the tab's session holds an uncommitted transaction.
pub fn tx_badge(cx: &App) -> AnyElement {
    let color = cx.theme().warning;
    div()
        .id("tx-open")
        .flex_none()
        .mr_1()
        .px(u(6.))
        .py(u(1.))
        .rounded(u(4.))
        .border_1()
        .border_color(color.opacity(0.4))
        .bg(color.opacity(0.12))
        .text_size(u(11.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(color)
        .child("Transaction open")
        .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("Run COMMIT or ROLLBACK. Closing the tab rolls it back.").build(window, cx))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn risky_statements() {
        let plain = |sql: &str| risk_message(Driver::Postgres, ConnColor::None, "dev", sql);
        assert!(plain("SELECT 1").is_none());
        assert!(plain("UPDATE t SET a = 1 WHERE id = 2").is_none());
        assert!(plain("DELETE FROM t").unwrap().starts_with("DELETE without WHERE"));
        let red = |sql: &str| risk_message(Driver::Postgres, ConnColor::Red, "prod", sql);
        assert!(red("SELECT 1").is_none());
        assert!(red("INSERT INTO t VALUES (1)").unwrap().contains("“prod”"));
        assert!(red("UPDATE t SET a = 1").unwrap().ends_with("This is a production connection."));
    }

    #[test]
    fn ddl_and_password_errors() {
        assert!(is_ddl(Driver::Postgres, "select 1; create table t (id int)"));
        assert!(!is_ddl(Driver::Postgres, "select 1; update t set a = 1"));
        assert!(is_password_error("connection “x” needs a password"));
        assert!(!is_password_error("syntax error at or near \"selec\""));
    }
}
