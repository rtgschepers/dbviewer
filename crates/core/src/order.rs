//! Default display order of projects and connections: projects A-Z, connections by environment,
//! then name, unless the user reordered them by hand.
use crate::model::{ConnColor, ConnectionConfig, Project};
use std::cmp::Ordering;

/// Case-insensitive natural compare, so "db2" sorts before "db10".
pub(crate) fn compare_names(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let take = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut s = String::new();
                    while let Some(c) = it.next_if(|c| c.is_ascii_digit()) {
                        s.push(c);
                    }
                    s
                };
                let (na, nb) = (take(&mut a), take(&mut b));
                let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(x), Some(y)) => {
                let ord = x.to_lowercase().cmp(y.to_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                a.next();
                b.next();
            }
        }
    }
}

/// Local (blue), Staging (green), Production (red), then other colors, as in the Go build's presets.
pub(crate) fn env_rank(color: ConnColor) -> u8 {
    match color {
        ConnColor::Blue => 0,
        ConnColor::Green => 1,
        ConnColor::Red => 2,
        _ => 3,
    }
}

/// Projects A-Z, or by sort_order once the user has reordered them.
pub(crate) fn sort_projects(list: &mut [Project], custom: bool) {
    if custom {
        list.sort_by(|a, b| {
            a.sort_order
                .cmp(&b.sort_order)
                .then_with(|| compare_names(&a.name, &b.name))
        });
    } else {
        list.sort_by(|a, b| compare_names(&a.name, &b.name));
    }
}

/// Connections by environment and name, or by sort_order once the user has dragged them.
pub(crate) fn sort_connections(list: &mut [ConnectionConfig], custom: bool) {
    if custom {
        list.sort_by(|a, b| {
            a.sort_order
                .cmp(&b.sort_order)
                .then_with(|| compare_names(&a.name, &b.name))
        });
    } else {
        list.sort_by(|a, b| {
            env_rank(a.color)
                .cmp(&env_rank(b.color))
                .then_with(|| compare_names(&a.name, &b.name))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_sort_naturally() {
        let mut v = vec!["db10", "DB2", "alpha", "Beta", "db02x", "db2"];
        v.sort_by(|a, b| compare_names(a, b));
        assert_eq!(v, ["alpha", "Beta", "DB2", "db2", "db02x", "db10"]);
    }

    #[test]
    fn connections_by_environment_then_name() {
        let c = |name: &str, color: ConnColor, sort_order: i64| ConnectionConfig {
            name: name.into(),
            color,
            sort_order,
            ..Default::default()
        };
        let mut v = vec![
            c("prod", ConnColor::Red, 0),
            c("misc", ConnColor::None, 1),
            c("b-stage", ConnColor::Green, 2),
            c("a-stage", ConnColor::Green, 3),
            c("local", ConnColor::Blue, 4),
        ];
        sort_connections(&mut v, false);
        let names: Vec<&str> = v.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["local", "a-stage", "b-stage", "prod", "misc"]);
        sort_connections(&mut v, true);
        let names: Vec<&str> = v.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["prod", "misc", "b-stage", "a-stage", "local"]);
    }

    #[test]
    fn projects_a_to_z_unless_custom() {
        let p = |name: &str, sort_order: i64| Project {
            name: name.into(),
            sort_order,
            ..Default::default()
        };
        let mut v = vec![p("Zeta", 0), p("alpha", 1), p("Mid", 2)];
        sort_projects(&mut v, false);
        assert_eq!(
            v.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["alpha", "Mid", "Zeta"]
        );
        sort_projects(&mut v, true);
        assert_eq!(
            v.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["Zeta", "alpha", "Mid"]
        );
    }
}
