//! #7857: rusqlite 0.43 hands scalar functions `&mut Context`; released registrations keep `fn(&Context)`.

use rusqlite::Connection;
use rusqlite::functions::{Context, FunctionFlags, SqlFnOutput};
use std::ffi::c_int;

pub(super) struct ReleasedScalarFunctions<'a>(pub(super) &'a Connection);

impl ReleasedScalarFunctions<'_> {
    pub(super) fn create_scalar_function<T: SqlFnOutput>(
        &self,
        fn_name: &str,
        n_arg: c_int,
        flags: FunctionFlags,
        x_func: impl Fn(&Context<'_>) -> rusqlite::Result<T> + Send + 'static,
    ) -> rusqlite::Result<()> {
        self.0
            .create_scalar_function(fn_name, n_arg, flags, move |ctx: &mut Context<'_>| {
                x_func(ctx)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doubled(ctx: &Context<'_>) -> rusqlite::Result<i64> {
        Ok(ctx.get::<i64>(0)? * 2)
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_shared_context_function_registers_and_runs() {
        let conn = Connection::open_in_memory().unwrap();
        ReleasedScalarFunctions(&conn)
            .create_scalar_function(
                "rsi_test_doubled",
                1,
                FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
                doubled,
            )
            .unwrap();
        let value: i64 = conn
            .query_row("SELECT rsi_test_doubled(21)", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, 42);
    }
}
