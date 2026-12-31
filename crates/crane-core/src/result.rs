//! Result data is stored column-wise in compact byte arenas: a million-row
//! table costs roughly the size of its text (no per-cell `String`), and any
//! cell is an O(1) slice lookup.

/// Borrowed view of one cell. `Null` is SQL NULL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellRef<'a> {
    Null,
    Data(&'a [u8]),
}

/// One column: metadata plus the append-only value arena.
pub struct ColumnData {
    name: String,
    numeric: bool,
    /// Cumulative byte offsets into `bytes`; row r spans `offsets[r]..offsets[r + 1]`.
    offsets: Vec<u32>,
    bytes: Vec<u8>,
    /// Null bitmap, one bit per row.
    nulls: Vec<u64>,
}

impl ColumnData {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn is_numeric(&self) -> bool {
        self.numeric
    }

    pub fn row_count(&self) -> usize {
        self.offsets.len() - 1
    }

    pub fn cell(&self, row: usize) -> CellRef<'_> {
        if row >= self.row_count() {
            return CellRef::Null;
        }
        if self.nulls[row / 64] & (1u64 << (row % 64)) != 0 {
            return CellRef::Null;
        }
        let start = self.offsets[row] as usize;
        let end = self.offsets[row + 1] as usize;
        CellRef::Data(&self.bytes[start..end])
    }

    /// Replaces one cell, rebuilding this column's arena (O(rows) for this
    /// column only; used right after a successful UPDATE).
    fn set_cell(&mut self, row: usize, value: Option<&str>) {
        let rows = self.row_count();
        if row >= rows {
            return;
        }
        let mut bytes = Vec::with_capacity(self.bytes.len() + value.map_or(0, str::len));
        let mut offsets = Vec::with_capacity(rows + 1);
        offsets.push(0);
        let mut nulls = vec![0u64; rows.div_ceil(64)];
        for r in 0..rows {
            let (data, is_null): (&[u8], bool) = if r == row {
                match value {
                    Some(text) => (text.as_bytes(), false),
                    None => (&[], true),
                }
            } else {
                match self.cell(r) {
                    CellRef::Null => (&[], true),
                    CellRef::Data(data) => (data, false),
                }
            };
            bytes.extend_from_slice(data);
            offsets.push(bytes.len() as u32);
            if is_null {
                nulls[r / 64] |= 1u64 << (r % 64);
            }
        }
        self.bytes = bytes;
        self.offsets = offsets;
        self.nulls = nulls;
    }
}

pub struct DataSet {
    columns: Vec<ColumnData>,
    row_count: usize,
}

impl DataSet {
    pub fn columns(&self) -> &[ColumnData] {
        &self.columns
    }

    pub fn row_count(&self) -> usize {
        self.row_count
    }

    pub fn cell(&self, row: usize, col: usize) -> CellRef<'_> {
        match self.columns.get(col) {
            Some(column) => column.cell(row),
            None => CellRef::Null,
        }
    }

    /// Replaces one cell's text (`None` = SQL NULL). Returns false when the
    /// coordinates are out of range.
    pub fn set_cell(&mut self, row: usize, col: usize, value: Option<&str>) -> bool {
        let Some(column) = self.columns.get_mut(col) else {
            return false;
        };
        if row >= self.row_count {
            return false;
        }
        column.set_cell(row, value);
        true
    }

    /// Appends another page with the same columns; false (no changes) when
    /// the column layout differs.
    pub fn append(&mut self, other: DataSet) -> bool {
        if other.columns.len() != self.columns.len()
            || other
                .columns
                .iter()
                .zip(&self.columns)
                .any(|(src, dst)| src.name != dst.name || src.numeric != dst.numeric)
        {
            return false;
        }
        let base_row = self.row_count;
        let new_rows = base_row + other.row_count;
        let words = new_rows.div_ceil(64);
        for (dst, src) in self.columns.iter_mut().zip(other.columns.into_iter()) {
            // Columns without NULLs still need their null bitmap grown so
            // cell(row) can inspect the new rows.
            if dst.nulls.len() < words {
                dst.nulls.resize(words, 0);
            }
            for r in 0..src.row_count() {
                match src.cell(r) {
                    CellRef::Null => {
                        let row = base_row + r;
                        let word = row / 64;
                        if dst.nulls.len() <= word {
                            dst.nulls.resize(word + 1, 0);
                        }
                        dst.nulls[word] |= 1u64 << (row % 64);
                    }
                    CellRef::Data(bytes) => dst.bytes.extend_from_slice(bytes),
                }
                dst.offsets.push(dst.bytes.len() as u32);
            }
        }
        self.row_count += other.row_count;
        true
    }
}

/// Appends rows column by column. Every column must receive exactly one push
/// per row before `end_row`; `finish` checks that invariant in debug builds.
pub struct DataSetBuilder {
    columns: Vec<ColumnData>,
    row_count: usize,
}

impl DataSetBuilder {
    pub fn new(columns: impl IntoIterator<Item = (String, bool)>) -> Self {
        let columns = columns
            .into_iter()
            .map(|(name, numeric)| ColumnData {
                name,
                numeric,
                offsets: vec![0],
                bytes: Vec::new(),
                nulls: Vec::new(),
            })
            .collect();
        Self {
            columns,
            row_count: 0,
        }
    }

    pub fn push_null(&mut self, column: usize) {
        self.push_bytes(column, &[], true);
    }

    pub fn push_text(&mut self, column: usize, text: &str) {
        self.push_bytes(column, text.as_bytes(), false);
    }

    pub fn end_row(&mut self) {
        self.row_count += 1;
    }

    pub fn finish(mut self) -> DataSet {
        let words = self.row_count.div_ceil(64);
        for column in &mut self.columns {
            debug_assert_eq!(column.row_count(), self.row_count);
            if column.nulls.len() < words {
                column.nulls.resize(words, 0);
            }
        }
        DataSet {
            columns: self.columns,
            row_count: self.row_count,
        }
    }

    fn push_bytes(&mut self, column: usize, data: &[u8], is_null: bool) {
        let col = &mut self.columns[column];
        col.bytes.extend_from_slice(data);
        col.offsets.push(col.bytes.len() as u32);
        if is_null {
            let row = col.offsets.len() - 2;
            let word = row / 64;
            if col.nulls.len() <= word {
                col.nulls.resize(word + 1, 0);
            }
            col.nulls[word] |= 1u64 << (row % 64);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_text_numbers_and_nulls_by_cell() {
        let mut builder = DataSetBuilder::new(vec![
            ("id".to_string(), true),
            ("nombre".to_string(), false),
            ("nota".to_string(), false),
        ]);
        builder.push_text(0, "1");
        builder.push_text(1, "Ana");
        builder.push_null(2);
        builder.end_row();
        builder.push_text(0, "2");
        builder.push_null(1);
        builder.push_text(2, "hola");
        builder.end_row();
        let data = builder.finish();

        assert_eq!(data.row_count(), 2);
        assert_eq!(data.columns().len(), 3);
        assert!(data.columns()[0].is_numeric());
        assert!(!data.columns()[1].is_numeric());
        assert_eq!(data.cell(0, 0), CellRef::Data(b"1"));
        assert_eq!(data.cell(0, 1), CellRef::Data(b"Ana"));
        assert_eq!(data.cell(0, 2), CellRef::Null);
        assert_eq!(data.cell(1, 1), CellRef::Null);
        assert_eq!(data.cell(1, 2), CellRef::Data(b"hola"));
        // Out-of-range reads behave as NULL instead of panicking.
        assert_eq!(data.cell(99, 0), CellRef::Null);
        assert_eq!(data.cell(0, 99), CellRef::Null);
    }

    #[test]
    fn set_cell_replaces_text_and_null_in_place() {
        let mut builder = DataSetBuilder::new(vec![
            ("id".to_string(), true),
            ("nombre".to_string(), false),
        ]);
        builder.push_text(0, "1");
        builder.push_text(1, "Ana");
        builder.end_row();
        builder.push_text(0, "2");
        builder.push_null(1);
        builder.end_row();
        let mut data = builder.finish();
        assert!(data.set_cell(0, 1, Some("Beatriz")));
        assert!(data.set_cell(1, 1, Some("Luis")));
        assert_eq!(data.cell(0, 1), CellRef::Data(b"Beatriz"));
        assert_eq!(data.cell(1, 1), CellRef::Data(b"Luis"));
        assert_eq!(data.cell(0, 0), CellRef::Data(b"1"));
        assert!(data.set_cell(0, 1, None));
        assert_eq!(data.cell(0, 1), CellRef::Null);
        assert_eq!(data.cell(1, 1), CellRef::Data(b"Luis"));
        assert!(!data.set_cell(9, 0, Some("x")));
        assert!(!data.set_cell(0, 9, Some("x")));
    }

    #[test]
    fn handles_more_than_one_null_word_of_rows() {
        let mut builder = DataSetBuilder::new(vec![("n".to_string(), true)]);
        for row in 0..130 {
            if row % 3 == 0 {
                builder.push_null(0);
            } else {
                builder.push_text(0, "x");
            }
            builder.end_row();
        }
        let data = builder.finish();
        assert_eq!(data.row_count(), 130);
        assert_eq!(data.cell(0, 0), CellRef::Null);
        assert_eq!(data.cell(1, 0), CellRef::Data(b"x"));
        assert_eq!(data.cell(129, 0), CellRef::Null);
    }
    #[test]
    fn append_concatenates_rows_and_preserves_nulls() {
        let mut first = DataSetBuilder::new(vec![
            ("id".to_string(), true),
            ("name".to_string(), false),
        ]);
        first.push_text(0, "1");
        first.push_null(1);
        first.end_row();
        let mut data = first.finish();
        let mut second = DataSetBuilder::new(vec![
            ("id".to_string(), true),
            ("name".to_string(), false),
        ]);
        second.push_text(0, "2");
        second.push_text(1, "Ana");
        second.end_row();
        second.push_null(0);
        second.push_text(1, "Luis");
        second.end_row();
        assert!(data.append(second.finish()));
        assert_eq!(data.row_count(), 3);
        assert_eq!(data.cell(0, 0), CellRef::Data(b"1"));
        assert_eq!(data.cell(0, 1), CellRef::Null);
        assert_eq!(data.cell(1, 0), CellRef::Data(b"2"));
        assert_eq!(data.cell(1, 1), CellRef::Data(b"Ana"));
        assert_eq!(data.cell(2, 0), CellRef::Null);
        assert_eq!(data.cell(2, 1), CellRef::Data(b"Luis"));
    }

    #[test]
    fn append_rejects_mismatched_columns_without_changing_rows() {
        let mut first = DataSetBuilder::new(vec![("id".to_string(), true)]);
        first.push_text(0, "1");
        first.end_row();
        let mut data = first.finish();
        let mut other = DataSetBuilder::new(vec![("other".to_string(), true)]);
        other.push_text(0, "2");
        other.end_row();
        assert!(!data.append(other.finish()));
        assert_eq!(data.row_count(), 1);
    }
    #[test]
    fn append_grows_null_bitmap_for_rows_past_word_boundary() {
        let mut first = DataSetBuilder::new(vec![("v".to_string(), false)]);
        for row in 0..130 {
            first.push_text(0, &row.to_string());
            first.end_row();
        }
        let mut data = first.finish();
        let mut second = DataSetBuilder::new(vec![("v".to_string(), false)]);
        for row in 130..260 {
            second.push_text(0, &row.to_string());
            second.end_row();
        }
        assert!(data.append(second.finish()));
        assert_eq!(data.row_count(), 260);
        assert_eq!(data.cell(259, 0), CellRef::Data(b"259"));
        assert_eq!(data.cell(256, 0), CellRef::Data(b"256"));
    }
}
