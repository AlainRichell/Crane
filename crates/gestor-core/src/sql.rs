//! SQL text helpers shared by the UI and the drivers.

/// MySQL identifier quoting: backticks, with embedded backticks doubled.
pub fn quote_ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_plain_and_backticked_identifiers() {
        assert_eq!(quote_ident("ventas"), "`ventas`");
        assert_eq!(quote_ident("we`ird"), "`we``ird`");
    }
}
