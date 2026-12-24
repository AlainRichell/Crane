//! Visual query builder model: filters, ordering and limit turn into one
//! parameterized `SELECT` plus a human-readable rendering for "Ver SQL".

use crate::sql::quote_ident;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operator {
    Eq,
    Ne,
    Gt,
    Lt,
    Ge,
    Le,
    Contains,
    StartsWith,
    EndsWith,
    IsNull,
    IsNotNull,
}

impl Operator {
    pub const ALL: [Operator; 11] = [
        Self::Eq,
        Self::Ne,
        Self::Gt,
        Self::Lt,
        Self::Ge,
        Self::Le,
        Self::Contains,
        Self::StartsWith,
        Self::EndsWith,
        Self::IsNull,
        Self::IsNotNull,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::Ne => "≠",
            Self::Gt => ">",
            Self::Lt => "<",
            Self::Ge => "≥",
            Self::Le => "≤",
            Self::Contains => "contiene",
            Self::StartsWith => "empieza con",
            Self::EndsWith => "termina con",
            Self::IsNull => "es nulo",
            Self::IsNotNull => "no es nulo",
        }
    }

    pub fn needs_value(self) -> bool {
        !matches!(self, Self::IsNull | Self::IsNotNull)
    }

    fn sql(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::Ne => "<>",
            Self::Gt => ">",
            Self::Lt => "<",
            Self::Ge => ">=",
            Self::Le => "<=",
            Self::Contains | Self::StartsWith | Self::EndsWith => "LIKE",
            Self::IsNull => "IS NULL",
            Self::IsNotNull => "IS NOT NULL",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Join {
    And,
    Or,
}

impl Join {
    pub const ALL: [Join; 2] = [Self::And, Self::Or];

    pub fn name(self) -> &'static str {
        match self {
            Self::And => "Y",
            Self::Or => "O",
        }
    }

    fn sql(self) -> &'static str {
        match self {
            Self::And => "AND",
            Self::Or => "OR",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortDir {
    Asc,
    Desc,
}

impl SortDir {
    pub const ALL: [SortDir; 2] = [Self::Asc, Self::Desc];

    pub fn name(self) -> &'static str {
        match self {
            Self::Asc => "Asc",
            Self::Desc => "Desc",
        }
    }

    fn sql(self) -> &'static str {
        match self {
            Self::Asc => "ASC",
            Self::Desc => "DESC",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Filter {
    pub column: String,
    pub operator: Operator,
    pub value: String,
    /// How this filter joins with the previous one; ignored on the first filter.
    pub join: Join,
}

#[derive(Clone, Debug, PartialEq)]
pub struct QuerySpec {
    pub database: String,
    pub table: String,
    pub filters: Vec<Filter>,
    pub order_by: Option<(String, SortDir)>,
    pub limit: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BuiltQuery {
    /// Parameterized SQL (`?` placeholders) sent to the driver with `params`.
    pub sql: String,
    pub params: Vec<String>,
    /// Same query with literals inlined, for display/copy only.
    pub display: String,
}

/// Escapes LIKE wildcards so the user's text matches literally (`\` is MySQL's
/// default LIKE escape character).
pub fn escape_like(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    for ch in value.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Single-quoted SQL string literal, used only for the displayed SQL.
pub fn quote_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        match ch {
            '\'' => out.push_str("''"),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            _ => out.push(ch),
        }
    }
    out.push('\'');
    out
}

pub fn build_query(spec: &QuerySpec) -> BuiltQuery {
    let base = format!(
        "SELECT * FROM {}.{}",
        quote_ident(&spec.database),
        quote_ident(&spec.table)
    );
    let mut sql = base.clone();
    let mut display = base;
    let mut params: Vec<String> = Vec::new();
    let mut where_sql: Vec<String> = Vec::new();
    let mut where_display: Vec<String> = Vec::new();

    for (index, filter) in spec.filters.iter().enumerate() {
        let column = quote_ident(&filter.column);
        let param = match filter.operator {
            Operator::Contains => Some(format!("%{}%", escape_like(&filter.value))),
            Operator::StartsWith => Some(format!("{}%", escape_like(&filter.value))),
            Operator::EndsWith => Some(format!("%{}", escape_like(&filter.value))),
            Operator::IsNull | Operator::IsNotNull => None,
            _ => Some(filter.value.clone()),
        };
        let (condition_sql, condition_display) = match &param {
            Some(value) => (
                format!("{column} {} ?", filter.operator.sql()),
                format!("{column} {} {}", filter.operator.sql(), quote_string(value)),
            ),
            None => {
                let text = format!("{column} {}", filter.operator.sql());
                (text.clone(), text)
            }
        };
        if index > 0 {
            where_sql.push(filter.join.sql().to_string());
            where_display.push(filter.join.sql().to_string());
        }
        where_sql.push(condition_sql);
        where_display.push(condition_display);
        if let Some(value) = param {
            params.push(value);
        }
    }

    if !where_sql.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&where_sql.join(" "));
        display.push_str(" WHERE ");
        display.push_str(&where_display.join(" "));
    }
    if let Some((column, direction)) = &spec.order_by {
        let order = format!(" ORDER BY {} {}", quote_ident(column), direction.sql());
        sql.push_str(&order);
        display.push_str(&order);
    }
    let limit = format!(" LIMIT {}", spec.limit);
    sql.push_str(&limit);
    display.push_str(&limit);

    BuiltQuery {
        sql,
        params,
        display,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> QuerySpec {
        QuerySpec {
            database: "ventas".into(),
            table: "clientes".into(),
            filters: Vec::new(),
            order_by: None,
            limit: 200,
        }
    }

    #[test]
    fn plain_spec_is_select_star_with_limit() {
        let built = build_query(&spec());
        assert_eq!(built.sql, "SELECT * FROM `ventas`.`clientes` LIMIT 200");
        assert_eq!(built.display, built.sql);
        assert!(built.params.is_empty());
    }

    #[test]
    fn filters_are_parameterized_with_joins() {
        let mut s = spec();
        s.filters = vec![
            Filter {
                column: "nombre".into(),
                operator: Operator::Eq,
                value: "Ana".into(),
                join: Join::And,
            },
            Filter {
                column: "correo".into(),
                operator: Operator::Contains,
                value: "50%_test".into(),
                join: Join::Or,
            },
        ];
        s.order_by = Some(("id".into(), SortDir::Desc));
        s.limit = 50;
        let built = build_query(&s);
        assert_eq!(
            built.sql,
            "SELECT * FROM `ventas`.`clientes` WHERE `nombre` = ? OR `correo` LIKE ? \
             ORDER BY `id` DESC LIMIT 50"
        );
        assert_eq!(built.params, vec!["Ana".to_string(), "%50\\%\\_test%".to_string()]);
        assert_eq!(
            built.display,
            "SELECT * FROM `ventas`.`clientes` WHERE `nombre` = 'Ana' OR `correo` LIKE '%50\\\\%\\\\_test%' \
             ORDER BY `id` DESC LIMIT 50"
        );
    }

    #[test]
    fn null_checks_take_no_parameter() {
        let mut s = spec();
        s.filters = vec![Filter {
            column: "nota".into(),
            operator: Operator::IsNull,
            value: "ignored".into(),
            join: Join::And,
        }];
        let built = build_query(&s);
        assert_eq!(
            built.sql,
            "SELECT * FROM `ventas`.`clientes` WHERE `nota` IS NULL LIMIT 200"
        );
        assert!(built.params.is_empty());
    }

    #[test]
    fn display_quotes_values_safely() {
        let mut s = spec();
        s.filters = vec![Filter {
            column: "nombre".into(),
            operator: Operator::Eq,
            value: "O'Hara\\x\n".into(),
            join: Join::And,
        }];
        let built = build_query(&s);
        assert_eq!(built.params, vec!["O'Hara\\x\n".to_string()]);
        assert!(built.display.contains("`nombre` = 'O''Hara\\\\x\\n'"), "{}", built.display);
    }

    #[test]
    fn like_escape_covers_wildcards_and_backslash() {
        assert_eq!(escape_like("a%b_c\\d"), "a\\%b\\_c\\\\d");
    }

    #[test]
    fn identifiers_are_quoted() {
        let mut s = spec();
        s.table = "we`ird".into();
        s.filters = vec![Filter {
            column: "co`l".into(),
            operator: Operator::Ge,
            value: "3".into(),
            join: Join::And,
        }];
        let built = build_query(&s);
        assert!(built.sql.contains("`ventas`.`we``ird`"));
        assert!(built.sql.contains("`co``l` >= ?"));
    }
}
