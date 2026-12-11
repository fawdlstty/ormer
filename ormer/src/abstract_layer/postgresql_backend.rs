use super::common::common_helpers;
use crate::abstract_layer::DbType;
use crate::abstract_layer::common::{SingleSqlStatement, SqlExecutor, SqlStatement};
use crate::db_first::{
    DbFirstColumn, DbFirstForeignKey, DbFirstIndex, DbFirstIndexColumn, DbFirstTable,
};
use crate::hooks::{HookContext, HookOperation};
use crate::migration::{SchemaColumn, schema_column_with_compression};
use crate::model::{
    DbBackendTypeMapper, DurationToInterval, Model, Row, Value, WritableModel,
    quote_qualified_identifier, split_schema_table_name,
};
use crate::query::builder::{
    FourTableSelect, InnerJoinedSelect, LeftJoinedSelect, MultiTableSelect, ProjectionSelect,
    RelatedSelect, RightJoinedSelect, Select, WhereExpr,
};
use crate::query::expr::SqlExpr;
use crate::query::filter::{
    FilterExpr, OrderBy, infer_filter_value_rust_type, infer_model_value_rust_type,
};
use crate::query::insert::{
    InsertAssignment, InsertConflict, IntoInsertAssignment, IntoInsertDefaultColumn,
};
use crate::query::update::UpdateAssignment;
use crate::query::update::{UpdateExpr, UpdateValue};
use crate::raw_sql::IntoRawSql;
use crate::utils::{FutureTraceExt, ResultTraceExt};
use crate::{
    impl_backend_executor_methods, impl_backend_four_table_executor_methods_with_lifetime,
    impl_backend_join_executor_methods_with_lifetime,
    impl_backend_multi_table_executor_methods_with_lifetime,
    impl_backend_related_executor_methods_with_lifetime, impl_insert_conflict_methods,
};
use bytes::{BufMut, Bytes, BytesMut};
use futures::SinkExt;
use postgres_types::{FromSql, FromSqlOwned, IsNull, ToSql, Type as PgType};
use std::collections::HashMap;
use std::marker::PhantomData;
use tokio_postgres::NoTls;
use tokio_postgres::types::Type;

type ModelUpdateBatch = common_helpers::ModelUpdateBatch;
type UpdateSqlBatch = Vec<(common_helpers::ModelSqlStatement, Vec<&'static str>)>;
type PostgreSQLParam = Box<dyn ToSql + Sync + Send>;
/// bb8 PostgreSQL 连接池句柄（内部为 Arc，clone 廉价）。
type PgPool = bb8::Pool<bb8_postgres::PostgresConnectionManager<NoTls>>;
/// 从 bb8 池租借的 PostgreSQL 连接（`Pool::get_owned` 取出，Drop 归还池并唤醒等待者）。
type PgPooledConnection = bb8::PooledConnection<'static, bb8_postgres::PostgresConnectionManager<NoTls>>;

fn pg_param_refs(params: &[PostgreSQLParam]) -> Vec<&(dyn ToSql + Sync)> {
    params
        .iter()
        .map(|param| param.as_ref() as &(dyn ToSql + Sync))
        .collect()
}

async fn pg_query_with_types(
    client: &tokio_postgres::Client,
    sql: &str,
    params: &[Value],
    rust_types: &[&str],
) -> crate::Result<Vec<tokio_postgres::Row>> {
    let pg_params = values_to_params_with_types(params, rust_types)?;
    let param_refs = pg_param_refs(&pg_params);
    traced_pg_query(client, sql, params, &param_refs).await
}

async fn pg_execute_with_types(
    client: &tokio_postgres::Client,
    sql: &str,
    params: &[Value],
    rust_types: &[&str],
) -> crate::Result<u64> {
    let pg_params = values_to_params_with_types(params, rust_types)?;
    let param_refs = pg_param_refs(&pg_params);
    traced_pg_execute(client, sql, params, &param_refs).await
}

async fn pg_query_for_query(
    client: &tokio_postgres::Client,
    sql: &str,
    params: &[Value],
    rust_types: &[&str],
) -> crate::Result<Vec<tokio_postgres::Row>> {
    let pg_params = values_to_params_for_query(params, rust_types)?;
    let param_refs = pg_param_refs(&pg_params);
    traced_pg_query(client, sql, params, &param_refs).await
}

async fn pg_query_untyped(
    client: &tokio_postgres::Client,
    sql: &str,
    params: &[Value],
) -> crate::Result<Vec<tokio_postgres::Row>> {
    let pg_params = values_to_params(params)?;
    let param_refs = pg_param_refs(&pg_params);
    traced_pg_query(client, sql, params, &param_refs).await
}

async fn pg_execute_untyped(
    client: &tokio_postgres::Client,
    sql: &str,
    params: &[Value],
) -> crate::Result<u64> {
    let pg_params = values_to_params(params)?;
    let param_refs = pg_param_refs(&pg_params);
    traced_pg_execute(client, sql, params, &param_refs).await
}

async fn traced_pg_query(
    client: &tokio_postgres::Client,
    sql: &str,
    trace_params: &[Value],
    params: &[&(dyn ToSql + Sync)],
) -> crate::Result<Vec<tokio_postgres::Row>> {
    let trace = crate::sql_trace::start_sql_trace(sql, trace_params);
    match client.query(trace.sql(), params).await {
        Ok(rows) => {
            trace.finish_ok();
            Ok(rows)
        }
        Err(error) => {
            // 结构化 SQLSTATE 优先（L10）：trace 包装层拍平成字符串前先提取
            // code，文本启发式仅兜底
            let code = error.code().map(|state| state.code().to_string());
            let error = trace.finish_external_error("tokio_postgres::Client::query", error);
            Err(error.with_driver_code(code))
        }
    }
}

async fn traced_pg_execute(
    client: &tokio_postgres::Client,
    sql: &str,
    trace_params: &[Value],
    params: &[&(dyn ToSql + Sync)],
) -> crate::Result<u64> {
    let trace = crate::sql_trace::start_sql_trace(sql, trace_params);
    match client.execute(trace.sql(), params).await {
        Ok(rows) => {
            trace.finish_ok();
            Ok(rows)
        }
        Err(error) => {
            // 同上：结构化 SQLSTATE 优先
            let code = error.code().map(|state| state.code().to_string());
            let error = trace.finish_external_error("tokio_postgres::Client::execute", error);
            Err(error.with_driver_code(code))
        }
    }
}

async fn traced_pg_execute_empty(client: &tokio_postgres::Client, sql: &str) -> crate::Result<u64> {
    traced_pg_execute(client, sql, &[], &[]).await
}

/// QuestDB 语句缓存绕过 helper：QuestDB 路径的查询/执行语句统一经此入口。
///
/// QuestDB 的 PG-wire 服务端按语句文本缓存执行计划，同一会话内 DDL 后缓存
/// 不失效：迁移序列（DDL → `questdb_schema_columns` / `migration_history`）、
/// 建表后的首个语句等可能命中 DDL 前的旧计划、读到旧结构。本 helper 在语句
/// 末尾追加唯一 nonce 注释，使每次执行都使用新的语句 key，绕过服务端语句
/// 缓存；代价是 QuestDB 上无法复用已准备语句（可接受）。非 QuestDB 后端
/// 原样返回语句，命名 prepared statement 的复用不受影响。
fn questdb_nonce_sql(db_type: DbType, sql: &str) -> std::borrow::Cow<'_, str> {
    if !db_type.is_questdb() {
        return std::borrow::Cow::Borrowed(sql);
    }
    static NONCE_SEQUENCE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let sequence = NONCE_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    std::borrow::Cow::Owned(format!("{sql} /* ormer-qdb-nonce:{nanos}-{sequence} */"))
}

/// 能力矩阵门控：`auto_increment: false` 的连接（QuestDB 复用本后端）拒绝
/// 含自增列的模型写入。PostgreSQL 直接放行；无自增列时不做任何判定。
fn ensure_auto_increment_supported<T: Model>(db_type: DbType) -> crate::Result<()> {
    if T::COLUMN_SCHEMA.iter().any(|column| column.is_auto_increment) {
        crate::Capabilities::ensure(
            db_type,
            |caps| caps.auto_increment,
            "auto-increment insert returning",
        )?;
    }
    Ok(())
}

fn pg_column_rust_type<T: Model>(column: &str) -> Option<&'static str> {
    let column = column.rsplit('.').next().unwrap_or(column);
    T::COLUMN_SCHEMA
        .iter()
        .find(|schema| schema.name == column)
        .map(|schema| schema.data_type.unwrap_or(schema.rust_type))
}

fn pg_collect_update_value_rust_types<T: Model>(
    column: &str,
    value: &UpdateValue,
    rust_types: &mut Vec<&'static str>,
) {
    let column_rust_type = pg_column_rust_type::<T>(column).unwrap_or("String");
    match value {
        UpdateValue::Literal(value) => {
            rust_types.push(if matches!(value, crate::model::Value::Null) {
                column_rust_type
            } else {
                infer_model_value_rust_type(value)
            })
        }
        UpdateValue::Expr(expr) => {
            pg_collect_update_expr_rust_types::<T>(column_rust_type, expr, rust_types)
        }
    }
}

fn pg_collect_update_expr_rust_types<T: Model>(
    column_rust_type: &'static str,
    expr: &UpdateExpr,
    rust_types: &mut Vec<&'static str>,
) {
    match expr {
        UpdateExpr::Column(_) | UpdateExpr::IncomingColumn(_) => {}
        UpdateExpr::Value(value) => {
            rust_types.push(if matches!(value, crate::model::Value::Null) {
                column_rust_type
            } else {
                infer_model_value_rust_type(value)
            })
        }
        UpdateExpr::Binary { left, right, .. } => {
            pg_collect_update_expr_rust_types::<T>(column_rust_type, left, rust_types);
            pg_collect_update_expr_rust_types::<T>(column_rust_type, right, rust_types);
        }
        UpdateExpr::Sql(expr) => {
            pg_collect_sql_expr_param_rust_types::<T>(expr, rust_types);
        }
    }
}

fn pg_collect_conflict_rust_types<T: Model>(
    conflict: &InsertConflict,
    rust_types: &mut Vec<&'static str>,
) {
    if let Some(target_filter) = &conflict.target_filter {
        pg_collect_filter_param_rust_types::<T>(target_filter, rust_types);
    }
    for assignment in &conflict.assignments {
        pg_collect_update_value_rust_types::<T>(&assignment.column, &assignment.value, rust_types);
    }
    if let Some(filter) = &conflict.update_filter {
        pg_collect_filter_param_rust_types::<T>(filter, rust_types);
    }
}

pub(crate) fn pg_insert_param_rust_types<T: Model>(
    row_count: usize,
    conflict: Option<&InsertConflict>,
) -> Vec<&'static str> {
    let insert_types: Vec<&str> = T::COLUMN_SCHEMA
        .iter()
        .filter(|col| !col.is_auto_increment)
        .map(|col| col.data_type.unwrap_or(col.rust_type))
        .collect();
    let mut rust_types = Vec::with_capacity(row_count * insert_types.len());
    for _ in 0..row_count {
        rust_types.extend(insert_types.iter().copied());
    }
    if let Some(conflict) = conflict {
        pg_collect_conflict_rust_types::<T>(conflict, &mut rust_types);
    }
    rust_types
}

const POSTGRES_COPY_MIN_ROWS: usize = 1024;

/// 有自增列的批量插入语句组：按绑定参数上限分块（列集为不含自增列的
/// `insert_columns`），每块追加 `RETURNING {pk}` 并推导参数类型；
/// 行数未超限时仍为单条语句，语句形态与历史行为一致。
fn pg_auto_increment_returning_batch<M: Model>(
    refs: &[&M],
    conflict: Option<&InsertConflict>,
) -> crate::Result<SqlStatement> {
    let statements = common_helpers::build_chunked_insert_statements_for_columns::<M>(
        DbType::PostgreSQL,
        M::insert_columns().len(),
        refs,
        |chunk| {
            let (sql, params) = common_helpers::build_insert_statement_with_conflict::<M>(
                DbType::PostgreSQL,
                chunk,
                conflict,
            )?;
            Ok(common_helpers::InsertSqlStatement {
                sql,
                params,
                row_count: chunk.len(),
            })
        },
    )?;
    let pk_col = M::COLUMN_SCHEMA
        .iter()
        .find(|c| c.is_auto_increment)
        .map(|c| c.name)
        .unwrap_or("id");

    Ok(SqlStatement::batch(
        DbType::PostgreSQL,
        statements
            .into_iter()
            .map(|statement| {
                let rust_types = pg_insert_param_rust_types::<M>(statement.row_count, conflict);
                SingleSqlStatement::new(
                    format!("{} RETURNING {pk_col}", statement.sql),
                    statement.params,
                )
                .with_param_rust_types(rust_types)
            })
            .collect(),
    ))
}

/// 按实际写入列推导 upsert 语句的参数类型（行数 × 每行列类型）。
fn pg_upsert_param_rust_types<T: Model>(row_count: usize, columns: &[&str]) -> Vec<&'static str> {
    let per_row: Vec<&'static str> = columns
        .iter()
        .filter_map(|column| {
            T::COLUMN_SCHEMA
                .iter()
                .find(|schema| schema.name == *column)
                .map(|schema| schema.data_type.unwrap_or(schema.rust_type))
        })
        .collect();
    let mut rust_types = Vec::with_capacity(row_count * per_row.len());
    for _ in 0..row_count {
        rust_types.extend(per_row.iter().copied());
    }
    rust_types
}

/// 构建批量 insert-or-ignore 语句组（`ON CONFLICT (pk) DO NOTHING`，按绑定
/// 参数上限分块）：`Database::insert_or_ignore_batch` 与执行器 to_sql 共用
/// 同一入口，to_sql 展示与实际执行的语句保持一致。
fn build_pg_insert_or_ignore_statements<T: Model>(
    table_name: &str,
    models: &[&T],
) -> crate::Result<Vec<common_helpers::InsertSqlStatement>> {
    let columns = T::insert_columns();
    let primary_key =
        common_helpers::quote_column_list(DbType::PostgreSQL, T::primary_key_columns());
    common_helpers::build_chunked_insert_statements::<T>(DbType::PostgreSQL, models, |chunk| {
        let (mut sql, params) = common_helpers::build_batch_insert_statement::<T>(
            DbType::PostgreSQL,
            "INSERT INTO",
            table_name,
            &columns,
            chunk,
            common_helpers::BatchInsertValuesMode::WithoutAutoIncrement,
        );
        sql.push_str(&format!(" ON CONFLICT ({primary_key}) DO NOTHING"));
        Ok(common_helpers::InsertSqlStatement {
            sql,
            params,
            row_count: chunk.len(),
        })
    })
}

fn pg_copy_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn pg_copy_value(value: &Value) -> Option<String> {
    match value {
        Value::Integer(value) => Some(value.to_string()),
        Value::BigInt(value) => Some(value.to_string()),
        Value::Duration(value) => Some(value.to_interval_string()),
        Value::Text(value) => Some(pg_copy_escape(value)),
        Value::Real(value) => Some(value.to_string()),
        Value::Decimal(value) => Some(value.to_string()),
        Value::BigDecimal(value) => Some(value.to_string()),
        Value::Boolean(value) => Some(value.to_string()),
        Value::DateTime(value) => Some(value.to_string()),
        Value::Date(value) => Some(value.to_string()),
        Value::Time(value) => Some(value.to_string()),
        Value::Json(value) => Some(pg_copy_escape(&value.to_string())),
        Value::Uuid(value) => Some(value.to_string()),
        Value::Null => Some("\\N".to_string()),
        Value::Bytes(_)
        | Value::TextArray(_)
        | Value::IntegerArray(_)
        | Value::BigIntArray(_)
        | Value::NullableBigIntArray(_) => None,
    }
}

fn pg_copy_insert_payload<T: Model>(models: &[&T]) -> Option<String> {
    let mut payload = String::new();
    for model in models {
        for (index, value) in model.insert_values().iter().enumerate() {
            if index > 0 {
                payload.push('\t');
            }
            payload.push_str(&pg_copy_value(value)?);
        }
        payload.push('\n');
    }
    Some(payload)
}

fn pg_copy_insert_statement<T: Model>(models: &[&T]) -> crate::Result<String> {
    let columns = T::insert_columns();
    let table_name = common_helpers::routed_insert_table_name::<T>(DbType::PostgreSQL, models)?;
    Ok(format!(
        "COPY {} ({}) FROM STDIN",
        quote_qualified_identifier(DbType::PostgreSQL, &table_name),
        common_helpers::quote_column_list(DbType::PostgreSQL, &columns)
    ))
}

fn pg_should_use_copy_insert<T: Model>(models: &[&T], conflict: Option<&InsertConflict>) -> bool {
    models.len() >= POSTGRES_COPY_MIN_ROWS
        && common_helpers::auto_increment_column::<T>().is_none()
        && !conflict.is_some_and(InsertConflict::is_configured)
        && !T::insert_columns().is_empty()
}

async fn pg_try_copy_insert<T: Model>(
    client: &tokio_postgres::Client,
    models: &[&T],
) -> crate::Result<bool> {
    let Some(payload) = pg_copy_insert_payload(models) else {
        return Ok(false);
    };
    let copy_sql = pg_copy_insert_statement::<T>(models)?;
    let sink = client.copy_in(&copy_sql).await?;
    let mut sink = std::pin::pin!(sink);
    sink.send(Bytes::from(payload)).await?;
    sink.finish().await?;
    Ok(true)
}

/// PostgreSQL 类型映射器
pub struct PostgreSQLTypeMapper;

#[derive(Debug, Clone, Copy)]
struct PgInterval {
    microseconds: i64,
    days: i32,
    months: i32,
}

impl<'a> FromSql<'a> for PgInterval {
    fn from_sql(_: &PgType, raw: &[u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        use byteorder::{BigEndian, ReadBytesExt};
        let mut raw = raw;
        let microseconds = raw.read_i64::<BigEndian>()?;
        let days = raw.read_i32::<BigEndian>()?;
        let months = raw.read_i32::<BigEndian>()?;
        Ok(Self {
            microseconds,
            days,
            months,
        })
    }

    postgres_types::accepts!(INTERVAL);
}

impl ToSql for PgInterval {
    fn to_sql(
        &self,
        _: &PgType,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        out.put_i64(self.microseconds);
        out.put_i32(self.days);
        out.put_i32(self.months);
        Ok(IsNull::No)
    }

    postgres_types::accepts!(INTERVAL);
    postgres_types::to_sql_checked!();
}

#[derive(Debug, Clone)]
struct PgTextParam(String);

impl From<String> for PgTextParam {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl ToSql for PgTextParam {
    fn to_sql(
        &self,
        ty: &PgType,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        <&str as ToSql>::to_sql(&self.0.as_str(), ty, out)
    }

    fn accepts(ty: &PgType) -> bool {
        matches!(
            *ty,
            PgType::VARCHAR | PgType::TEXT | PgType::BPCHAR | PgType::NAME | PgType::UNKNOWN
        ) || matches!(ty.kind(), postgres_types::Kind::Enum(_))
            || matches!(ty.name(), "citext" | "ltree" | "lquery" | "ltxtquery")
    }

    fn encode_format(&self, _ty: &PgType) -> postgres_types::Format {
        postgres_types::Format::Text
    }

    postgres_types::to_sql_checked!();
}

#[derive(Debug, Clone)]
struct PgNumericTextParam(String);

impl ToSql for PgNumericTextParam {
    fn to_sql(
        &self,
        _: &PgType,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        out.put_slice(self.0.as_bytes());
        Ok(IsNull::No)
    }

    fn accepts(ty: &PgType) -> bool {
        matches!(*ty, PgType::NUMERIC | PgType::UNKNOWN)
    }

    fn encode_format(&self, _ty: &PgType) -> postgres_types::Format {
        postgres_types::Format::Text
    }

    postgres_types::to_sql_checked!();
}

#[derive(Debug, Clone)]
struct PgMaybeNumericTextParam(Option<String>);

impl ToSql for PgMaybeNumericTextParam {
    fn to_sql(
        &self,
        ty: &PgType,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match &self.0 {
            Some(value) => PgNumericTextParam(value.clone()).to_sql(ty, out),
            None => Ok(IsNull::Yes),
        }
    }

    fn accepts(ty: &PgType) -> bool {
        PgNumericTextParam::accepts(ty)
    }

    fn encode_format(&self, _ty: &PgType) -> postgres_types::Format {
        postgres_types::Format::Text
    }

    postgres_types::to_sql_checked!();
}

#[derive(Debug, Clone)]
struct PgNumericText(String);

impl<'a> FromSql<'a> for PgNumericText {
    fn from_sql(
        ty: &PgType,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if *ty != PgType::NUMERIC {
            return Err("expected NUMERIC".into());
        }
        Ok(Self(postgres_numeric_to_string(raw)?))
    }

    fn accepts(ty: &PgType) -> bool {
        *ty == PgType::NUMERIC
    }
}

#[derive(Debug, Clone)]
struct PgMaybeTextParam(Option<String>);

impl ToSql for PgMaybeTextParam {
    fn to_sql(
        &self,
        ty: &PgType,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match &self.0 {
            Some(value) => <&str as ToSql>::to_sql(&value.as_str(), ty, out),
            None => Ok(IsNull::Yes),
        }
    }

    fn accepts(ty: &PgType) -> bool {
        PgTextParam::accepts(ty)
    }

    fn encode_format(&self, _ty: &PgType) -> postgres_types::Format {
        postgres_types::Format::Text
    }

    postgres_types::to_sql_checked!();
}

#[derive(Debug, Clone, Copy)]
struct PgDateTimeParam(chrono::DateTime<chrono::Utc>);

impl ToSql for PgDateTimeParam {
    fn to_sql(
        &self,
        ty: &PgType,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        if *ty == PgType::TIMESTAMP {
            self.0.naive_utc().to_sql(ty, out)
        } else {
            self.0.to_sql(ty, out)
        }
    }

    fn accepts(ty: &PgType) -> bool {
        matches!(*ty, PgType::TIMESTAMP | PgType::TIMESTAMPTZ)
    }

    postgres_types::to_sql_checked!();
}

#[derive(Debug, Clone, Copy)]
struct PgMaybeDateTimeParam(Option<chrono::DateTime<chrono::Utc>>);

impl ToSql for PgMaybeDateTimeParam {
    fn to_sql(
        &self,
        ty: &PgType,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match self.0 {
            Some(value) => PgDateTimeParam(value).to_sql(ty, out),
            None => Ok(IsNull::Yes),
        }
    }

    fn accepts(ty: &PgType) -> bool {
        PgDateTimeParam::accepts(ty)
    }

    postgres_types::to_sql_checked!();
}

/// Json/JSONB 列参数：裸 `String` 的 `accepts` 不含 JSONB，二进制协议下服务端把
/// 参数推断为 jsonb 即报 "cannot convert between the Rust type String and jsonb"。
/// 文本格式下 json 与 jsonb 的输入表示相同，统一以文本编码并接受两种目标类型。
#[derive(Debug, Clone)]
struct PgJsonParam(serde_json::Value);

impl ToSql for PgJsonParam {
    fn to_sql(
        &self,
        _: &PgType,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        out.put_slice(self.0.to_string().as_bytes());
        Ok(IsNull::No)
    }

    fn accepts(ty: &PgType) -> bool {
        matches!(*ty, PgType::JSON | PgType::JSONB | PgType::UNKNOWN)
    }

    fn encode_format(&self, _ty: &PgType) -> postgres_types::Format {
        postgres_types::Format::Text
    }

    postgres_types::to_sql_checked!();
}

#[derive(Debug, Clone)]
struct PgMaybeJsonParam(Option<serde_json::Value>);

impl ToSql for PgMaybeJsonParam {
    fn to_sql(
        &self,
        ty: &PgType,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match &self.0 {
            Some(value) => PgJsonParam(value.clone()).to_sql(ty, out),
            None => Ok(IsNull::Yes),
        }
    }

    fn accepts(ty: &PgType) -> bool {
        PgJsonParam::accepts(ty)
    }

    fn encode_format(&self, _ty: &PgType) -> postgres_types::Format {
        postgres_types::Format::Text
    }

    postgres_types::to_sql_checked!();
}

/// Json/JSONB 列读取：json 的二进制表示即 UTF-8 文本；jsonb 的二进制表示
/// 前置 1 字节格式版本号，读取时剥离。
#[derive(Debug, Clone)]
struct PgJsonText(serde_json::Value);

impl<'a> FromSql<'a> for PgJsonText {
    fn from_sql(
        ty: &PgType,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        let payload = match *ty {
            PgType::JSONB => {
                if raw.is_empty() || raw[0] != 1 {
                    return Err("unsupported jsonb binary version".into());
                }
                &raw[1..]
            }
            _ => raw,
        };
        Ok(Self(serde_json::from_slice(payload)?))
    }

    fn accepts(ty: &PgType) -> bool {
        matches!(*ty, PgType::JSON | PgType::JSONB)
    }
}

#[derive(Debug, Clone)]
struct PgEnumText(String);

impl<'a> FromSql<'a> for PgEnumText {
    fn from_sql(
        ty: &PgType,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(<&str as FromSql>::from_sql(ty, raw)?.to_string()))
    }

    fn accepts(ty: &PgType) -> bool {
        matches!(ty.kind(), postgres_types::Kind::Enum(_))
            || matches!(
                *ty,
                PgType::VARCHAR | PgType::TEXT | PgType::BPCHAR | PgType::NAME | PgType::UNKNOWN
            )
    }
}

fn to_postgres_interval(duration: std::time::Duration) -> PgInterval {
    let micros_u128 = duration.as_micros();
    let micros = micros_u128.min(i64::MAX as u128) as i64;
    let days = micros / 86_400_000_000;
    let micros_after_days = micros - days * 86_400_000_000;
    PgInterval {
        microseconds: micros_after_days,
        days: days as i32,
        months: 0,
    }
}

fn from_postgres_interval(interval: PgInterval) -> std::time::Duration {
    let month_micros = i128::from(interval.months) * 30 * 86_400_000_000i128;
    let day_micros = i128::from(interval.days) * 86_400_000_000i128;
    let total_micros = month_micros + day_micros + i128::from(interval.microseconds);
    if total_micros <= 0 {
        std::time::Duration::ZERO
    } else {
        std::time::Duration::from_micros(total_micros.min(u64::MAX as i128) as u64)
    }
}

fn postgres_numeric_to_string(
    raw: &[u8],
) -> Result<String, Box<dyn std::error::Error + Sync + Send>> {
    use byteorder::{BigEndian, ReadBytesExt};
    const NUMERIC_NEG: u16 = 0x4000;
    const NUMERIC_NAN: u16 = 0xC000;
    const NUMERIC_PINF: u16 = 0xD000;
    const NUMERIC_NINF: u16 = 0xF000;

    let mut cursor = raw;
    let digit_count = cursor.read_u16::<BigEndian>()? as usize;
    let weight = cursor.read_i16::<BigEndian>()?;
    let sign = cursor.read_u16::<BigEndian>()?;
    let display_scale = cursor.read_u16::<BigEndian>()? as usize;

    match sign {
        NUMERIC_NAN => Ok("NaN".to_string()),
        NUMERIC_PINF => Ok("Infinity".to_string()),
        NUMERIC_NINF => Ok("-Infinity".to_string()),
        NUMERIC_NEG | 0 => {
            let mut groups = Vec::with_capacity(digit_count);
            for _ in 0..digit_count {
                groups.push(cursor.read_u16::<BigEndian>()?);
            }

            let integer_groups = (weight + 1).max(0) as usize;
            let mut digits = String::new();
            if integer_groups == 0 {
                digits.push('0');
            } else {
                for i in 0..integer_groups {
                    let group = groups.get(i).copied().unwrap_or(0);
                    if i == 0 {
                        digits.push_str(&group.to_string());
                    } else {
                        digits.push_str(&format!("{group:04}"));
                    }
                }
            }

            if display_scale > 0 {
                digits.push('.');
                let fraction_groups = display_scale.div_ceil(4);
                for i in integer_groups..integer_groups + fraction_groups {
                    let group = groups.get(i).copied().unwrap_or(0);
                    digits.push_str(&format!("{group:04}"));
                }
                digits.truncate(digits.len() - fraction_groups * 4 + display_scale);
            }

            if sign == NUMERIC_NEG && digits != "0" {
                digits.insert(0, '-');
            }
            Ok(digits)
        }
        _ => Err("invalid NUMERIC sign".into()),
    }
}

fn pg_datetime_value_from_row(
    row: &tokio_postgres::Row,
    idx: usize,
) -> crate::Result<Option<chrono::DateTime<chrono::Utc>>> {
    if let Ok(value) = row.try_get::<_, Option<chrono::DateTime<chrono::Utc>>>(idx) {
        return Ok(value);
    }
    if let Ok(value) = row.try_get::<_, Option<chrono::NaiveDateTime>>(idx) {
        return Ok(
            value.map(|value| chrono::DateTime::from_naive_utc_and_offset(value, chrono::Utc))
        );
    }
    Err(crate::ormer_error!(
        "Failed to parse column at index {idx} (expected PostgreSQL timestamp type)"
    ))
}

fn pg_date_value_from_row(
    row: &tokio_postgres::Row,
    idx: usize,
) -> crate::Result<Option<chrono::NaiveDate>> {
    row.try_get(idx).map_err(|err| {
        crate::ormer_error!(
            "Failed to parse column at index {idx} (expected PostgreSQL date type): {err}"
        )
    })
}

fn pg_time_value_from_row(
    row: &tokio_postgres::Row,
    idx: usize,
) -> crate::Result<Option<chrono::NaiveTime>> {
    row.try_get(idx).map_err(|err| {
        crate::ormer_error!(
            "Failed to parse column at index {idx} (expected PostgreSQL time type): {err}"
        )
    })
}

fn pg_try_get<T: FromSqlOwned>(
    row: &tokio_postgres::Row,
    idx: usize,
    expected_type: &'static str,
) -> crate::Result<Option<T>> {
    let actual_type = row
        .columns()
        .get(idx)
        .map(|column| column.type_().name())
        .unwrap_or("<out of range>");
    row.try_get(idx).map_err(|err| {
        let column = row
            .columns()
            .get(idx)
            .map(|column| column.name().to_string())
            .unwrap_or_else(|| format!("<index {idx}>"));
        crate::OrmerError::decode_at(
            column,
            expected_type,
            format!(
                "Failed to parse column at index {idx} (expected {expected_type}, actual PostgreSQL type {actual_type}): {err}"
            ),
        )
    })
}

fn pg_model_column_rust_type<T: Model>(column: &str) -> Option<&'static str> {
    let column = column.rsplit('.').next().unwrap_or(column);
    T::COLUMN_SCHEMA
        .iter()
        .find(|schema| schema.name == column)
        .map(|schema| schema.data_type.unwrap_or(schema.rust_type))
}

fn pg_collect_update_expr_param_rust_types<T: Model>(
    expr: &UpdateExpr,
    column: &str,
    rust_types: &mut Vec<&'static str>,
) {
    match expr {
        UpdateExpr::Column(_) | UpdateExpr::IncomingColumn(_) => {}
        UpdateExpr::Value(value) => rust_types.push(
            pg_model_column_rust_type::<T>(column)
                .unwrap_or_else(|| infer_model_value_rust_type(value)),
        ),
        UpdateExpr::Binary { left, right, .. } => {
            pg_collect_update_expr_param_rust_types::<T>(left, column, rust_types);
            pg_collect_update_expr_param_rust_types::<T>(right, column, rust_types);
        }
        UpdateExpr::Sql(expr) => {
            pg_collect_sql_expr_param_rust_types::<T>(expr, rust_types);
        }
    }
}

fn pg_collect_update_assignment_param_rust_types<T: Model>(
    assignment: &UpdateAssignment,
    rust_types: &mut Vec<&'static str>,
) {
    match &assignment.value {
        UpdateValue::Literal(value) => rust_types.push(
            pg_model_column_rust_type::<T>(&assignment.column)
                .unwrap_or_else(|| infer_model_value_rust_type(value)),
        ),
        UpdateValue::Expr(expr) => {
            pg_collect_update_expr_param_rust_types::<T>(expr, &assignment.column, rust_types);
        }
    }
}

fn pg_model_statement_param_rust_types<T: Model>(
    statement: &common_helpers::ModelSqlStatement,
) -> Option<Vec<&'static str>> {
    statement.param_columns.as_ref().map(|columns| {
        columns
            .iter()
            .zip(&statement.params)
            .map(|(column, value)| {
                pg_model_column_rust_type::<T>(column)
                    .unwrap_or_else(|| infer_model_value_rust_type(value))
            })
            .collect()
    })
}

fn is_vec_i32_type(rust_type: &str) -> bool {
    matches!(
        rust_type,
        "Vec<i32>" | "std::vec::Vec<i32>" | "alloc::vec::Vec<i32>"
    )
}

fn is_vec_i64_type(rust_type: &str) -> bool {
    matches!(
        rust_type,
        "Vec<i64>" | "std::vec::Vec<i64>" | "alloc::vec::Vec<i64>"
    )
}

fn is_vec_option_i64_type(rust_type: &str) -> bool {
    matches!(
        rust_type,
        "Vec<Option<i64>>" | "std::vec::Vec<Option<i64>>" | "alloc::vec::Vec<Option<i64>>"
    )
}

fn is_vec_string_type(rust_type: &str) -> bool {
    matches!(
        rust_type,
        "Vec<String>" | "std::vec::Vec<String>" | "alloc::vec::Vec<String>"
    )
}

fn pg_value_from_row_cell(
    row: &tokio_postgres::Row,
    idx: usize,
    rust_type: &'static str,
    is_nullable: bool,
    enum_variants: Option<&[&str]>,
) -> crate::Result<crate::model::Value> {
    if enum_variants.is_some() {
        let value: Option<PgEnumText> = pg_try_get(row, idx, rust_type)?;
        return Ok(match value {
            Some(value) => crate::model::Value::Text(value.0),
            None => {
                if is_nullable {
                    crate::model::Value::Null
                } else {
                    return Err(crate::ormer_error!(format!(
                        "Failed to parse non-nullable column at index {} (expected enum type {})",
                        idx, rust_type
                    )));
                }
            }
        });
    }

    if is_vec_i32_type(rust_type) {
        let value: Option<Vec<i32>> = pg_try_get(row, idx, "Vec<i32>")?;
        return match value {
            Some(value) => Ok(crate::model::Value::IntegerArray(value)),
            None if is_nullable => Ok(crate::model::Value::Null),
            None => Err(crate::ormer_error!(format!(
                "Failed to parse non-nullable column at index {} (expected Vec<i32> type)",
                idx
            ))),
        };
    }

    if is_vec_i64_type(rust_type) {
        let value: Option<Vec<i64>> = pg_try_get(row, idx, "Vec<i64>")?;
        return match value {
            Some(value) => Ok(crate::model::Value::BigIntArray(value)),
            None if is_nullable => Ok(crate::model::Value::Null),
            None => Err(crate::ormer_error!(format!(
                "Failed to parse non-nullable column at index {} (expected Vec<i64> type)",
                idx
            ))),
        };
    }

    if is_vec_option_i64_type(rust_type) {
        let value: Option<Vec<Option<i64>>> = pg_try_get(row, idx, "Vec<Option<i64>>")?;
        return match value {
            Some(value) => Ok(crate::model::Value::NullableBigIntArray(value)),
            None if is_nullable => Ok(crate::model::Value::Null),
            None => Err(crate::ormer_error!(format!(
                "Failed to parse non-nullable column at index {} (expected Vec<Option<i64>> type)",
                idx
            ))),
        };
    }

    if is_vec_string_type(rust_type) {
        let value: Option<Vec<String>> = pg_try_get(row, idx, "Vec<String>")?;
        return match value {
            Some(value) => Ok(crate::model::Value::TextArray(value)),
            None if is_nullable => Ok(crate::model::Value::Null),
            None => Err(crate::ormer_error!(format!(
                "Failed to parse non-nullable column at index {} (expected Vec<String> type)",
                idx
            ))),
        };
    }

    if is_nullable {
        match rust_type {
            "i8" | "i16" | "i32" | "u8" | "u16" | "u32" => {
                let value: Option<i32> = pg_try_get(row, idx, "i32")?;
                Ok(value
                    .map(|value| crate::model::Value::Integer(value as i64))
                    .unwrap_or(crate::model::Value::Null))
            }
            "i64" | "u64" | "usize" | "isize" => {
                let value: Option<i64> = pg_try_get(row, idx, "i64")?;
                Ok(value
                    .map(crate::model::Value::Integer)
                    .unwrap_or(crate::model::Value::Null))
            }
            "Duration" | "std::time::Duration" => {
                let value: Option<PgInterval> = pg_try_get(row, idx, "Duration")?;
                Ok(value
                    .map(|value| crate::model::Value::Duration(from_postgres_interval(value)))
                    .unwrap_or(crate::model::Value::Null))
            }
            "Uuid" | "uuid::Uuid" => {
                let value: Option<uuid::Uuid> = pg_try_get(row, idx, "uuid::Uuid")?;
                Ok(value
                    .map(crate::model::Value::Uuid)
                    .unwrap_or(crate::model::Value::Null))
            }
            "String" => {
                let value: Option<String> = pg_try_get(row, idx, "String")?;
                Ok(value
                    .map(crate::model::Value::Text)
                    .unwrap_or(crate::model::Value::Null))
            }
            "f32" | "f64" => {
                let value: Option<f64> = pg_try_get(row, idx, "f64")?;
                Ok(value
                    .map(crate::model::Value::Real)
                    .unwrap_or(crate::model::Value::Null))
            }
            "Decimal" | "rust_decimal::Decimal" => {
                let value: Option<PgNumericText> = pg_try_get(row, idx, "Decimal")?;
                Ok(value
                    .map(|value| crate::model::Value::Decimal(value.0))
                    .unwrap_or(crate::model::Value::Null))
            }
            "BigDecimal" | "bigdecimal::BigDecimal" => {
                let value: Option<PgNumericText> = pg_try_get(row, idx, "BigDecimal")?;
                Ok(value
                    .map(|value| crate::model::Value::BigDecimal(value.0))
                    .unwrap_or(crate::model::Value::Null))
            }
            "bool" => {
                let value: Option<bool> = pg_try_get(row, idx, "bool")?;
                Ok(match value {
                    Some(true) => crate::model::Value::Integer(1),
                    Some(false) => crate::model::Value::Integer(0),
                    None => crate::model::Value::Null,
                })
            }
            "Vec<u8>" | "std::vec::Vec<u8>" | "alloc::vec::Vec<u8>" | "&[u8]" => {
                let value: Option<Vec<u8>> = pg_try_get(row, idx, "Vec<u8>")?;
                Ok(value
                    .map(crate::model::Value::Bytes)
                    .unwrap_or(crate::model::Value::Null))
            }
            "NaiveDateTime"
            | "chrono::NaiveDateTime"
            | "DateTime"
            | "DateTime<Utc>"
            | "chrono::DateTime"
            | "chrono::DateTime<chrono::Utc>" => Ok(pg_datetime_value_from_row(row, idx)?
                .map(crate::model::Value::DateTime)
                .unwrap_or(crate::model::Value::Null)),
            "NaiveDate" | "chrono::NaiveDate" => Ok(pg_date_value_from_row(row, idx)?
                .map(crate::model::Value::Date)
                .unwrap_or(crate::model::Value::Null)),
            "NaiveTime" | "chrono::NaiveTime" => Ok(pg_time_value_from_row(row, idx)?
                .map(crate::model::Value::Time)
                .unwrap_or(crate::model::Value::Null)),
            "JsonValue" | "serde_json::Value" => {
                let value: Option<PgJsonText> = pg_try_get(row, idx, "JsonValue")?;
                Ok(value
                    .map(|value| crate::model::Value::Json(value.0))
                    .unwrap_or(crate::model::Value::Null))
            }
            _ => Err(crate::ormer_error!(
                "Unsupported nullable column type: {rust_type}"
            )),
        }
    } else {
        match rust_type {
            "i8" | "i16" | "i32" | "u8" | "u16" | "u32" => {
                let value: Option<i32> = pg_try_get(row, idx, "i32")?;
                value
                    .map(|value| crate::model::Value::Integer(value as i64))
                    .ok_or_else(|| {
                        crate::ormer_error!(format!(
                            "Failed to parse non-nullable column at index {} (expected integer type)",
                            idx
                        ))
                    })
            }
            "i64" | "u64" | "usize" | "isize" => {
                let value: Option<i64> = pg_try_get(row, idx, "i64")?;
                value.map(crate::model::Value::Integer).ok_or_else(|| {
                    crate::ormer_error!(format!(
                        "Failed to parse non-nullable column at index {} (expected i64 type)",
                        idx
                    ))
                })
            }
            "Duration" | "std::time::Duration" => {
                let value: Option<PgInterval> = pg_try_get(row, idx, "Duration")?;
                value
                    .map(|value| crate::model::Value::Duration(from_postgres_interval(value)))
                    .ok_or_else(|| {
                        crate::ormer_error!(format!(
                            "Failed to parse non-nullable column at index {} (expected Duration type)",
                            idx
                        ))
                    })
            }
            "Uuid" | "uuid::Uuid" => {
                let value: Option<uuid::Uuid> = pg_try_get(row, idx, "uuid::Uuid")?;
                value.map(crate::model::Value::Uuid).ok_or_else(|| {
                    crate::ormer_error!(format!(
                        "Failed to parse non-nullable column at index {} (expected uuid::Uuid type)",
                        idx
                    ))
                })
            }
            "String" => {
                let value: Option<String> = pg_try_get(row, idx, "String")?;
                value.map(crate::model::Value::Text).ok_or_else(|| {
                    crate::ormer_error!(format!(
                        "Failed to parse non-nullable column at index {} (expected String type)",
                        idx
                    ))
                })
            }
            "f32" | "f64" => {
                let value: Option<f64> = pg_try_get(row, idx, "f64")?;
                value.map(crate::model::Value::Real).ok_or_else(|| {
                    crate::ormer_error!(format!(
                        "Failed to parse non-nullable column at index {} (expected float type)",
                        idx
                    ))
                })
            }
            "Decimal" | "rust_decimal::Decimal" => {
                let value: Option<PgNumericText> = pg_try_get(row, idx, "Decimal")?;
                value
                    .map(|value| crate::model::Value::Decimal(value.0))
                    .ok_or_else(|| {
                        crate::ormer_error!(format!(
                            "Failed to parse non-nullable column at index {} (expected Decimal type)",
                            idx
                        ))
                    })
            }
            "BigDecimal" | "bigdecimal::BigDecimal" => {
                let value: Option<PgNumericText> = pg_try_get(row, idx, "BigDecimal")?;
                value
                    .map(|value| crate::model::Value::BigDecimal(value.0))
                    .ok_or_else(|| {
                        crate::ormer_error!(format!(
                            "Failed to parse non-nullable column at index {} (expected BigDecimal type)",
                            idx
                        ))
                    })
            }
            "bool" => {
                let value: Option<bool> = pg_try_get(row, idx, "bool")?;
                match value {
                    Some(true) => Ok(crate::model::Value::Integer(1)),
                    Some(false) => Ok(crate::model::Value::Integer(0)),
                    None => Err(crate::ormer_error!(format!(
                        "Failed to parse non-nullable column at index {} (expected bool type)",
                        idx
                    ))),
                }
            }
            "Vec<u8>" | "std::vec::Vec<u8>" | "alloc::vec::Vec<u8>" | "&[u8]" => {
                let value: Option<Vec<u8>> = pg_try_get(row, idx, "Vec<u8>")?;
                value.map(crate::model::Value::Bytes).ok_or_else(|| {
                    crate::ormer_error!(format!(
                        "Failed to parse non-nullable column at index {} (expected Vec<u8> type)",
                        idx
                    ))
                })
            }
            "NaiveDateTime"
            | "chrono::NaiveDateTime"
            | "DateTime"
            | "DateTime<Utc>"
            | "chrono::DateTime"
            | "chrono::DateTime<chrono::Utc>" => pg_datetime_value_from_row(row, idx)?
                .map(crate::model::Value::DateTime)
                .ok_or_else(|| {
                    crate::ormer_error!(format!(
                        "Failed to parse non-nullable column at index {} (expected timestamp type)",
                        idx
                    ))
                }),
            "NaiveDate" | "chrono::NaiveDate" => pg_date_value_from_row(row, idx)?
                .map(crate::model::Value::Date)
                .ok_or_else(|| {
                    crate::ormer_error!(format!(
                        "Failed to parse non-nullable column at index {} (expected date type)",
                        idx
                    ))
                }),
            "NaiveTime" | "chrono::NaiveTime" => pg_time_value_from_row(row, idx)?
                .map(crate::model::Value::Time)
                .ok_or_else(|| {
                    crate::ormer_error!(format!(
                        "Failed to parse non-nullable column at index {} (expected time type)",
                        idx
                    ))
                }),
            "JsonValue" | "serde_json::Value" => {
                let value: Option<PgJsonText> = pg_try_get(row, idx, "JsonValue")?;
                value
                    .map(|value| crate::model::Value::Json(value.0))
                    .ok_or_else(|| {
                        crate::ormer_error!(format!(
                            "Failed to parse non-nullable column at index {} (expected json type)",
                            idx
                        ))
                    })
            }
            _ => Err(crate::ormer_error!("Unsupported column type: {rust_type}")),
        }
    }
}

fn pg_model_value_from_row<T: Model>(
    row: &tokio_postgres::Row,
    schema_idx: usize,
    row_idx: usize,
) -> crate::Result<crate::model::Value> {
    let column = &T::COLUMN_SCHEMA[schema_idx];
    let rust_type = column.data_type.unwrap_or(column.rust_type);
    pg_value_from_row_cell(
        row,
        row_idx,
        rust_type,
        column.is_nullable,
        column.enum_variants,
    )
}

fn pg_outer_join_model_value_from_row<T: Model>(
    row: &tokio_postgres::Row,
    schema_idx: usize,
    row_idx: usize,
) -> crate::Result<crate::model::Value> {
    let column = &T::COLUMN_SCHEMA[schema_idx];
    let rust_type = column.data_type.unwrap_or(column.rust_type);
    pg_value_from_row_cell(row, row_idx, rust_type, true, column.enum_variants)
}

fn pg_decode_model_from_row<T: Model>(row: &tokio_postgres::Row) -> crate::Result<T> {
    common_helpers::decode_model_from_indexed_values::<T, _>(0, |i| {
        pg_model_value_from_row::<T>(row, i, i)
    })
}

fn pg_decode_returning_model_from_row<T: Model>(row: &tokio_postgres::Row) -> crate::Result<T> {
    common_helpers::decode_model_from_indexed_values::<T, _>(0, |i| convert_postgres_value(row, i))
}

fn pg_decode_row_values_from_row<V: crate::model::FromRowValues>(
    row: &tokio_postgres::Row,
    column_count: usize,
) -> crate::Result<V> {
    common_helpers::decode_row_values_from_indexed_values(column_count, |i| {
        convert_postgres_value(row, i)
    })
}

fn pg_collect_filter_param_rust_types<T: Model>(
    filter: &FilterExpr,
    rust_types: &mut Vec<&'static str>,
) {
    match filter {
        FilterExpr::Comparison {
            column,
            operator,
            value,
        } => {
            let rust_type = pg_model_column_rust_type::<T>(column)
                .unwrap_or_else(|| infer_filter_value_rust_type(value));
            rust_types.push(
                if operator == "@>"
                    && is_vec_string_type(rust_type)
                    && matches!(value, crate::query::filter::Value::Text(_))
                {
                    "String"
                } else {
                    rust_type
                },
            );
        }
        FilterExpr::In { column, values } | FilterExpr::NotIn { column, values } => {
            let rust_type = pg_model_column_rust_type::<T>(column);
            for value in values {
                rust_types.push(rust_type.unwrap_or_else(|| infer_filter_value_rust_type(value)));
            }
        }
        FilterExpr::InSubquery {
            subquery_params, ..
        }
        | FilterExpr::NotInSubquery {
            subquery_params, ..
        } => {
            rust_types.extend(subquery_params.iter().map(infer_model_value_rust_type));
        }
        FilterExpr::InSubqueryDynamic { subquery, .. }
        | FilterExpr::NotInSubqueryDynamic { subquery, .. }
        | FilterExpr::ExistsDynamic { subquery }
        | FilterExpr::NotExistsDynamic { subquery } => {
            rust_types.extend(
                subquery
                    .params(crate::abstract_layer::DbType::PostgreSQL)
                    .iter()
                    .map(infer_model_value_rust_type),
            );
        }
        FilterExpr::And(left, right) | FilterExpr::Or(left, right) => {
            pg_collect_filter_param_rust_types::<T>(left, rust_types);
            pg_collect_filter_param_rust_types::<T>(right, rust_types);
        }
        FilterExpr::RelationExists { filter, .. }
        | FilterExpr::ThroughRelationExists { filter, .. } => {
            if let Some(filter) = filter {
                pg_collect_filter_param_rust_types::<T>(filter, rust_types);
            }
        }
        FilterExpr::Between { column, min, max } => {
            let rust_type = pg_model_column_rust_type::<T>(column);
            rust_types.push(rust_type.unwrap_or_else(|| infer_filter_value_rust_type(min)));
            rust_types.push(rust_type.unwrap_or_else(|| infer_filter_value_rust_type(max)));
        }
        FilterExpr::Exists {
            subquery_params, ..
        }
        | FilterExpr::NotExists {
            subquery_params, ..
        } => {
            rust_types.extend(subquery_params.iter().map(infer_model_value_rust_type));
        }
        FilterExpr::ColumnComparison { .. }
        | FilterExpr::IsNull { .. }
        | FilterExpr::IsNotNull { .. }
        | FilterExpr::InvalidDynamicField { .. }
        | FilterExpr::Unsupported { .. } => {}
        FilterExpr::ExprComparison { left, right, .. } => {
            pg_collect_sql_expr_param_rust_types::<T>(left, rust_types);
            pg_collect_sql_expr_param_rust_types::<T>(right, rust_types);
        }
        FilterExpr::ExprIn { expr, values } | FilterExpr::ExprNotIn { expr, values } => {
            pg_collect_sql_expr_param_rust_types::<T>(expr, rust_types);
            for value in values {
                pg_collect_sql_expr_param_rust_types::<T>(value, rust_types);
            }
        }
        FilterExpr::ExprBetween { expr, min, max } => {
            pg_collect_sql_expr_param_rust_types::<T>(expr, rust_types);
            pg_collect_sql_expr_param_rust_types::<T>(min, rust_types);
            pg_collect_sql_expr_param_rust_types::<T>(max, rust_types);
        }
        FilterExpr::ExprIsNull { expr } | FilterExpr::ExprIsNotNull { expr } => {
            pg_collect_sql_expr_param_rust_types::<T>(expr, rust_types);
        }
        FilterExpr::ExprPredicate { expr } => {
            pg_collect_sql_expr_param_rust_types::<T>(expr, rust_types);
        }
        FilterExpr::TextSearch { expr, .. } => {
            pg_collect_sql_expr_param_rust_types::<T>(expr, rust_types);
            rust_types.push("String");
        }
        FilterExpr::FullTextSearch(search) => {
            for expr in &search.exprs {
                pg_collect_sql_expr_param_rust_types::<T>(expr, rust_types);
            }
            rust_types.push("String");
            if search.language.is_some() {
                rust_types.push("String");
            }
        }
    }
}

fn pg_collect_sql_expr_param_rust_types<T: Model>(
    expr: &SqlExpr,
    rust_types: &mut Vec<&'static str>,
) {
    match expr {
        SqlExpr::Column(_) => {}
        SqlExpr::Raw(raw) => {
            for segment in raw.segments() {
                if let crate::query::expr::RawExprSegment::Expr(expr) = segment {
                    pg_collect_sql_expr_param_rust_types::<T>(expr, rust_types);
                }
            }
        }
        SqlExpr::Value(value) => rust_types.push(infer_model_value_rust_type(value)),
        SqlExpr::Binary { left, right, .. } => {
            pg_collect_sql_expr_param_rust_types::<T>(left, rust_types);
            pg_collect_sql_expr_param_rust_types::<T>(right, rust_types);
        }
        SqlExpr::Function { args, .. } | SqlExpr::Row(args) => {
            for arg in args {
                pg_collect_sql_expr_param_rust_types::<T>(arg, rust_types);
            }
        }
        SqlExpr::WindowFunction { args, over, .. } => {
            for arg in args {
                pg_collect_sql_expr_param_rust_types::<T>(arg, rust_types);
            }
            for expr in &over.partition_by {
                pg_collect_sql_expr_param_rust_types::<T>(expr, rust_types);
            }
            pg_collect_order_by_param_rust_types::<T>(&over.order_by, rust_types);
        }
        SqlExpr::DateTrunc { expr, .. }
        | SqlExpr::DatePart { expr, .. }
        | SqlExpr::AtTimeZone { expr, .. } => {
            pg_collect_sql_expr_param_rust_types::<T>(expr, rust_types);
        }
        SqlExpr::DateAdd { expr, amount, .. } => {
            pg_collect_sql_expr_param_rust_types::<T>(expr, rust_types);
            pg_collect_sql_expr_param_rust_types::<T>(amount, rust_types);
        }
        SqlExpr::DateDiff { left, right, .. } => {
            pg_collect_sql_expr_param_rust_types::<T>(left, rust_types);
            pg_collect_sql_expr_param_rust_types::<T>(right, rust_types);
        }
        SqlExpr::Now => {}
        SqlExpr::Cast { expr, .. }
        | SqlExpr::Collate { expr, .. }
        | SqlExpr::JsonText { expr, .. }
        | SqlExpr::JsonPathText { expr, .. }
        | SqlExpr::JsonPathValue { expr, .. }
        | SqlExpr::JsonPathExists { expr, .. }
        | SqlExpr::ArrayLen { expr } => {
            pg_collect_sql_expr_param_rust_types::<T>(expr, rust_types);
        }
        SqlExpr::JsonContains { left, right }
        | SqlExpr::ArrayContains { left, right }
        | SqlExpr::ArrayOverlaps { left, right } => {
            pg_collect_sql_expr_param_rust_types::<T>(left, rust_types);
            pg_collect_sql_expr_param_rust_types::<T>(right, rust_types);
        }
        SqlExpr::JsonSet { expr, value, .. } => {
            pg_collect_sql_expr_param_rust_types::<T>(expr, rust_types);
            pg_collect_sql_expr_param_rust_types::<T>(value, rust_types);
        }
        SqlExpr::JsonRemove { expr, .. } => {
            pg_collect_sql_expr_param_rust_types::<T>(expr, rust_types);
        }
        SqlExpr::Aggregate {
            expr,
            filter,
            order_by,
            over,
            ..
        } => {
            pg_collect_sql_expr_param_rust_types::<T>(expr, rust_types);
            if let Some(filter) = filter {
                pg_collect_filter_param_rust_types::<T>(filter, rust_types);
            }
            pg_collect_order_by_param_rust_types::<T>(order_by, rust_types);
            if let Some(over) = over {
                for expr in &over.partition_by {
                    pg_collect_sql_expr_param_rust_types::<T>(expr, rust_types);
                }
                pg_collect_order_by_param_rust_types::<T>(&over.order_by, rust_types);
            }
        }
        SqlExpr::CaseMatch {
            expr,
            branches,
            else_expr,
        } => {
            pg_collect_sql_expr_param_rust_types::<T>(expr, rust_types);
            for (when, then) in branches {
                pg_collect_sql_expr_param_rust_types::<T>(when, rust_types);
                pg_collect_sql_expr_param_rust_types::<T>(then, rust_types);
            }
            pg_collect_sql_expr_param_rust_types::<T>(else_expr, rust_types);
        }
    }
}

fn pg_collect_order_by_param_rust_types<T: Model>(
    order_by: &[OrderBy],
    rust_types: &mut Vec<&'static str>,
) {
    for order in order_by {
        if let Some(expr) = order.cloned_expr() {
            pg_collect_sql_expr_param_rust_types::<T>(&expr, rust_types);
        }
    }
}

impl DbBackendTypeMapper for PostgreSQLTypeMapper {
    fn sql_type(
        rust_type: &str,
        is_primary: bool,
        is_auto_increment: bool,
        is_nullable: bool,
        enum_variants: Option<&[&str]>,
    ) -> String {
        // PostgreSQL 支持 ENUM 类型
        if enum_variants.is_some() {
            // 使用 rust_type 作为 ENUM 类型名（需要小蛇形命名）
            let enum_name = to_snake_case(rust_type);
            return common_helpers::sql_type_with_nullability(&enum_name, is_nullable);
        }

        // 自增列（SERIAL 族）先于主键分支处理：复合主键建表路径传
        // is_primary=false 只为省列级 PRIMARY KEY，序列默认值仍须生成
        // （2026-11-04 复合主键超表 id 被降级普通 bigint 实证）
        if is_auto_increment {
            let serial_type = match rust_type {
                "i8" | "i16" | "i32" => "SERIAL",
                "i64" | "u16" | "u32" | "u64" | "usize" | "isize" => "BIGSERIAL",
                "u8" => "SMALLSERIAL", // PostgreSQL 最小序列类型
                _ => "SERIAL",         // 默认使用 SERIAL
            };
            return if is_primary {
                format!("{serial_type} PRIMARY KEY")
            } else {
                serial_type.to_string()
            };
        }

        // 基础类型映射
        let base_type = match rust_type {
            // 整数类型
            "i8" => "SMALLINT",
            "i16" => "SMALLINT",
            "i32" => "INTEGER",
            "i64" => "BIGINT",
            "isize" => "BIGINT",
            // 无符号整数（PostgreSQL 不原生支持，使用有符号类型模拟）
            "u8" => "SMALLINT",
            "u16" => "INTEGER",
            "u32" => "BIGINT",
            "u64" => "BIGINT",
            "usize" => "BIGINT",
            // 浮点类型
            "f32" => "REAL",
            "f64" => "DOUBLE PRECISION",
            "Decimal" | "rust_decimal::Decimal" | "BigDecimal" | "bigdecimal::BigDecimal" => {
                "NUMERIC"
            }
            // 字符串类型
            "String" => "TEXT",
            // 布尔类型
            "bool" => "BOOLEAN",
            // 时长类型
            "Duration" | "std::time::Duration" => "INTERVAL",
            // 字节数组
            "Vec<u8>" | "&[u8]" => "BYTEA",
            // PostgreSQL 原生数组
            "Vec<i32>" | "std::vec::Vec<i32>" | "alloc::vec::Vec<i32>" => "INTEGER[]",
            "Vec<i64>" | "std::vec::Vec<i64>" | "alloc::vec::Vec<i64>" => "BIGINT[]",
            "Vec<Option<i64>>" | "std::vec::Vec<Option<i64>>" | "alloc::vec::Vec<Option<i64>>" => {
                "BIGINT[]"
            }
            "Vec<String>" | "std::vec::Vec<String>" | "alloc::vec::Vec<String>" => "TEXT[]",
            // UUID 类型（如果使用 uuid crate）
            "Uuid" | "uuid::Uuid" => "UUID",
            // 日期时间类型（如果使用 chrono crate）。"DateTime<Utc>"：模型字段
            // 经 use chrono::{DateTime, Utc} 引入时 quote 出的是非限定形态，
            // 缺它会把 timestamptz 列误判为 TEXT（2026-11-04 调度服务回归实证）
            "DateTime"
            | "DateTime<Utc>"
            | "chrono::DateTime"
            | "chrono::DateTime<chrono::Utc>" => "TIMESTAMPTZ",
            "NaiveDateTime" | "chrono::NaiveDateTime" => "TIMESTAMPTZ",
            "NaiveDate" | "chrono::NaiveDate" => "DATE",
            "NaiveTime" | "chrono::NaiveTime" => "TIME",
            // JSON 类型
            "JsonValue" | "serde_json::Value" => "JSONB",
            // 默认使用 TEXT
            _ => "TEXT",
        };

        // 首先处理主键类型（主键自动 NOT NULL）
        if is_primary {
            if is_auto_increment {
                let serial_type = match rust_type {
                    "i8" | "i16" | "i32" => "SERIAL",
                    "i64" | "u16" | "u32" | "u64" | "usize" | "isize" => "BIGSERIAL",
                    "u8" => "SMALLSERIAL", // PostgreSQL 最小序列类型
                    _ => "SERIAL",         // 默认使用 SERIAL
                };
                return format!("{serial_type} PRIMARY KEY");
            } else {
                return format!("{base_type} PRIMARY KEY");
            }
        }

        common_helpers::sql_type_with_nullability(base_type, is_nullable)
    }
}

/// 将驼峰命名转换为蛇形命名
pub(crate) fn to_snake_case(s: &str) -> String {
    let mut result = String::new();
    for (i, c) in s.chars().enumerate() {
        if c.is_uppercase() {
            if i > 0 {
                result.push('_');
            }
            result.push(c.to_lowercase().next().unwrap_or(c));
        } else {
            result.push(c);
        }
    }
    result
}

fn postgres_fk_action(action: &str) -> Option<&'static str> {
    match action.replace('_', " ").to_ascii_uppercase().as_str() {
        "A" => Some("NO ACTION"),
        "R" => Some("RESTRICT"),
        "C" => Some("CASCADE"),
        "N" => Some("SET NULL"),
        "D" => Some("SET DEFAULT"),
        "NO ACTION" => Some("NO ACTION"),
        "RESTRICT" => Some("RESTRICT"),
        "CASCADE" => Some("CASCADE"),
        "SET NULL" => Some("SET NULL"),
        "SET DEFAULT" => Some("SET DEFAULT"),
        _ => None,
    }
}

/// QuestDB 类型映射器
///
/// QuestDB uses the PostgreSQL wire protocol, but its storage dialect has no
/// constraints, sequences, or nullable column types.
pub struct QuestDBTypeMapper;

impl DbBackendTypeMapper for QuestDBTypeMapper {
    fn sql_type(
        rust_type: &str,
        _is_primary: bool,
        is_auto_increment: bool,
        _is_nullable: bool,
        enum_variants: Option<&[&str]>,
    ) -> String {
        if is_auto_increment {
            return "LONG".to_string();
        }
        if enum_variants.is_some() {
            return "SYMBOL".to_string();
        }
        let base_type = match rust_type {
            "i8" | "i16" => "SHORT",
            "i32" | "u8" | "u16" => "INT",
            "i64" | "u32" | "u64" | "usize" | "isize" => "LONG",
            "f32" => "FLOAT",
            "f64" => "DOUBLE",
            "Decimal" | "rust_decimal::Decimal" | "BigDecimal" | "bigdecimal::BigDecimal" => {
                "DOUBLE"
            }
            "String" => "STRING",
            "bool" => "BOOLEAN",
            "Duration" | "std::time::Duration" => "LONG",
            "Vec<u8>" | "&[u8]" => "BINARY",
            "Uuid" | "uuid::Uuid" => "UUID",
            "DateTime"
            | "chrono::DateTime"
            | "chrono::DateTime<chrono::Utc>"
            | "NaiveDateTime"
            | "chrono::NaiveDateTime" => "TIMESTAMP",
            "NaiveDate" | "chrono::NaiveDate" => "DATE",
            "NaiveTime" | "chrono::NaiveTime" => "STRING",
            "JsonValue" | "serde_json::Value" => "STRING",
            _ => "STRING",
        };
        base_type.to_string()
    }
}

/// PostgreSQL 连接句柄
///
/// - `Owned`：`Database::connect` 直连建立的独占连接（`Arc` 供事务共享同一 Client）。
/// - `Pooled`：从 bb8 连接池租借的连接，随持有者 Drop 自动归还池并唤醒等待者。
///
/// 通过 `Deref` 暴露 `&tokio_postgres::Client` 视图，连接的归还完全交给各持有者的 Drop。
enum PgClientHandle {
    Owned(std::sync::Arc<tokio_postgres::Client>),
    Pooled(PgPooledConnection),
}

impl std::ops::Deref for PgClientHandle {
    type Target = tokio_postgres::Client;

    fn deref(&self) -> &Self::Target {
        match self {
            PgClientHandle::Owned(client) => client,
            PgClientHandle::Pooled(pooled) => pooled,
        }
    }
}

/// PostgreSQL 数据库连接封装
pub struct Database {
    client: PgClientHandle,
    /// 事务专用连接的来源池（`begin` 时从这里另取独占连接）；直连模式为 `None`。
    pool: Option<PgPool>,
    db_type: DbType,
    /// 直连模式保存的连接配置（`apply_extension` 克隆改写目标库后另开连接）；
    /// `from_pool` 池化模式为 `None`（bb8-postgres 不暴露连接配置）。
    connect_config: Option<tokio_postgres::Config>,
    /// timescaledb 扩展是否可用（首次按块删除时探测，随连接缓存）。
    timescaledb: std::sync::OnceLock<bool>,
    /// 已确认存在的路由子表（TimescaleDB text 拆表），进程内缓存避免重复 DDL。
    routed_tables: tokio::sync::RwLock<std::collections::HashSet<String>>,
}

/// 创建表执行器
/// 在指定连接上确保路由子表存在（与 `create_table::<T>().with_table_name()`
/// 相同的 DDL 序列：枚举类型 + CREATE TABLE IF NOT EXISTS + hypertable + 索引）。
/// 所有语句均幂等，事务路径无缓存时重复执行也安全。
async fn ensure_routed_table_on_client<T: Model>(
    client: &tokio_postgres::Client,
    db_type: DbType,
    table: &str,
) -> crate::Result<()> {
    if table == T::table_name_for_db(db_type) {
        return Ok(());
    }
    // 事务专用连接无进程内缓存：先探测子表是否已存在，存在则跳过整套幂等
    // DDL（枚举 + CREATE TABLE + create_hypertable + 索引），避免事务内对
    // 同一路由子表的多次写入反复执行 DDL；触达时顺带为旧版本创建的子表
    // 幂等补挂列存压缩（进程级缓存，每表每进程一次）。
    if db_type == DbType::PostgreSQL && routed_table_exists(client, table).await? {
        mark_schema_ensured(db_type, table);
        ensure_existing_columnstore::<T>(client, db_type, table).await?;
        return Ok(());
    }
    let executor: CreateTableExecutor<'_, T> = CreateTableExecutor {
        client,
        db_type,
        table_name: Some(table.to_string()),
        route_columnstore: true,
        _marker: std::marker::PhantomData,
    };
    let sql = executor.to_sql()?;
    for statement in &sql.statements {
        let statement_sql = questdb_nonce_sql(db_type, &statement.sql);
        traced_pg_execute_empty(client, statement_sql.as_ref()).await?;
    }
    mark_schema_ensured(db_type, table);
    mark_columnstore_ensured(db_type, table);
    Ok(())
}

/// 数据库级管理 DDL 的标识符校验（CREATE/DROP DATABASE、CREATE EXTENSION
/// 均不支持参数绑定，拼接前防御；规则与统一层 ensure_extensions 共用）。
fn validate_admin_identifier(name: &str, what: &str) -> crate::Result<()> {
    if !crate::table_migrate::is_safe_identifier(name) {
        return Err(crate::ormer_error!(
            "invalid {what} {name:?}: must be a plain identifier"
        ));
    }
    Ok(())
}

/// 生成建库语句：`CREATE DATABASE "name"`（纯函数，供
/// [`Database::create_database`] 与形状测试使用）。
#[doc(hidden)]
pub fn create_database_sql(name: &str) -> crate::Result<String> {
    validate_admin_identifier(name, "database name")?;
    Ok(format!(
        "CREATE DATABASE {}",
        crate::model::quote_identifier(DbType::PostgreSQL, name)
    ))
}

/// 生成删库语句：`DROP DATABASE IF EXISTS "name" WITH (FORCE)`（恒带
/// FORCE：先终止该库全部连接；不存在视为已删，幂等）。
#[doc(hidden)]
pub fn drop_database_sql(name: &str) -> crate::Result<String> {
    validate_admin_identifier(name, "database name")?;
    Ok(format!(
        "DROP DATABASE IF EXISTS {} WITH (FORCE)",
        crate::model::quote_identifier(DbType::PostgreSQL, name)
    ))
}

/// 生成应用扩展语句：`CREATE EXTENSION IF NOT EXISTS "name" CASCADE`
/// （幂等 + CASCADE；CASCADE 用于等价替代现场 timescaledb 引导脚本，
/// 与 migrate_table 路径的 [`Database::ensure_extension`]（无 CASCADE）
/// 行为有意不同）。
#[doc(hidden)]
pub fn create_extension_sql(name: &str) -> crate::Result<String> {
    validate_admin_identifier(name, "extension name")?;
    Ok(format!(
        "CREATE EXTENSION IF NOT EXISTS {} CASCADE",
        crate::model::quote_identifier(DbType::PostgreSQL, name)
    ))
}

/// 探测路由子表是否已存在（`to_regclass`，缺表返回 NULL）。
async fn routed_table_exists(
    client: &tokio_postgres::Client,
    table: &str,
) -> crate::Result<bool> {
    let (schema, table_name) = split_schema_table_name(table, "public");
    let qualified = format!(
        "{}.{}",
        crate::model::quote_identifier(DbType::PostgreSQL, schema),
        crate::model::quote_identifier(DbType::PostgreSQL, table_name)
    );
    let row = client
        .query_opt("SELECT to_regclass($1::text) IS NOT NULL", &[&qualified])
        .trace()
        .await?;
    Ok(row.map(|row| row.get(0)).unwrap_or(false))
}

/// 剥出 schema 限定表名（如 `ticket.tickets`）里的 schema 段；无 schema
/// 前缀，或 QuestDB（无 schema 概念、表名本就剥掉前缀）返回 `None`。
fn schema_of_qualified_table(db_type: DbType, table_name: &str) -> Option<&str> {
    if db_type.is_questdb() {
        return None;
    }
    let (schema, _) = table_name.rsplit_once('.')?;
    if schema.is_empty() {
        return None;
    }
    Some(schema)
}

/// 进程级"已确认存在 schema"缓存：同 schema 多张表首次建表只需真正下发
/// 一次 CREATE SCHEMA，其余直接跳过（进程外删 schema 不感知，需重启进程）。
static ENSURED_SCHEMAS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::OnceLock::new();

fn ensured_schemas() -> std::sync::MutexGuard<'static, std::collections::HashSet<String>> {
    ENSURED_SCHEMAS
        .get_or_init(std::sync::Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 带 schema 限定的表名（如 `#[table = "ticket.tickets"]`）对应的幂等
/// 建 schema 语句；无 schema 前缀，或 schema 已在全局缓存中确认存在时
/// 返回 `None`，不再生成重复 DDL。
pub(crate) fn create_schema_sql_if_qualified(db_type: DbType, table_name: &str) -> Option<String> {
    let schema = schema_of_qualified_table(db_type, table_name)?;
    if ensured_schemas().contains(schema) {
        return None;
    }
    Some(format!(
        "CREATE SCHEMA IF NOT EXISTS {}",
        crate::model::quote_identifier(db_type, schema),
    ))
}

/// 建表语句执行成功后，把表名里的 schema 记入全局缓存。
fn mark_schema_ensured(db_type: DbType, table_name: &str) {
    if let Some(schema) = schema_of_qualified_table(db_type, table_name) {
        ensured_schemas().insert(schema.to_string());
    }
}

/// SQL 字符串字面量（单引号翻倍转义），用于 DO 块内无法参数化的字面量。
fn sql_string_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// 进程级"已补挂列存压缩"缓存：同一路由子表每进程只执行一次自适应 DO 块
/// （外部取消压缩不感知，需重启进程）。
static ENSURED_COLUMNSTORE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::OnceLock::new();

fn ensured_columnstore() -> std::sync::MutexGuard<'static, std::collections::HashSet<String>> {
    ENSURED_COLUMNSTORE
        .get_or_init(std::sync::Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn columnstore_ensured(db_type: DbType, table: &str) -> bool {
    ensured_columnstore().contains(&format!("{db_type:?}|{table}"))
}

fn mark_columnstore_ensured(db_type: DbType, table: &str) {
    ensured_columnstore().insert(format!("{db_type:?}|{table}"));
}

/// 生成 TimescaleDB 列存压缩 DDL（单条幂等 DO 块）。
///
/// 触发条件（满足其一）：模型声明 `#[columnstore]`（任意超表，不限路由拆表），
/// 或模型同时声明 route key 与 `#[hypertable]`（路由子表，原行为）。压缩参数
/// 优先级：模型 `#[columnstore(...)]` 声明 > 路由键推导 > chunk 时长/时间列默认。
///
/// 路由子表的路由列值在子表内固定，行存 heap 下逐行写盘；启用 columnstore
/// 后按批压缩，存量与增量 chunk 由自动压缩策略（policy）滚动压缩。压缩窗口
/// 默认取模型声明的 chunk 间隔，与 `create_hypertable` 的 chunk 时间对齐
/// （`#[columnstore(after = "...")]` 可显式覆盖）。
///
/// `segmentby` 默认：路由列在主键内时取路由列（满足"唯一索引必须包含全部
/// segmentby 列"的约束，路由列按批键存储零行开销）；否则置空，交由字典
/// 压缩处理子表内的固定值（此时主键不含路由列，任何含路由列的 segmentby
/// 都会让 chunk 压缩在运行时报唯一索引错误）。`#[columnstore(segment_by = "...")]`
/// 可显式覆盖（声明方需自行保证唯一索引包含全部 segmentby 列）。
///
/// `orderby` 默认 `"{时间列} DESC"`，`#[columnstore(order_by = "...")]` 可覆盖。
///
/// 仅 PostgreSQL 且模型有超表时间列时返回语句；无时间列的表是普通表，没有
/// 列存能力。DO 块在 TimescaleDB 不支持新版参数时降级旧版 `timescaledb.compress*`，
/// 仍不支持（如未装扩展）则整体静默跳过——列存是纯存储优化，失败不影响功能正确性。
pub(crate) fn hypertable_columnstore_sql<T: crate::model::Model>(
    db_type: DbType,
    table: &str,
) -> Option<String> {
    if db_type != DbType::PostgreSQL {
        return None;
    }
    let config = T::hypertable_columnstore_config();
    let route_key = T::hypertable_route_key();
    if config.is_none() && route_key.is_none() {
        return None;
    }
    let (time_column, chunk_interval) = T::hypertable_info()?;

    // segmentby 推导：模型声明优先；否则按路由键（路由列在主键内才取，见上
    // 文约束）；无声明无路由时空串。
    let route_segmentby = route_key.and_then(|route_key| {
        let route_in_primary = T::column_schema()
            .iter()
            .any(|column| column.is_primary && column.name == route_key);
        route_in_primary.then_some(route_key)
    });
    let effective_segmentby = config
        .and_then(|config| config.segment_by)
        .or(route_segmentby);

    let (schema, table_name) = split_schema_table_name(table, "public");
    let qualified = format!(
        "{}.{}",
        crate::model::quote_identifier(db_type, schema),
        crate::model::quote_identifier(db_type, table_name)
    );
    let regclass = sql_string_literal(&qualified);
    let segmentby = match effective_segmentby {
        Some(segment_by) => sql_string_literal(segment_by),
        None => "''".to_string(),
    };
    let legacy_segmentby = match effective_segmentby {
        Some(segment_by) => format!(
            "timescaledb.compress_segmentby = {}, ",
            sql_string_literal(segment_by)
        ),
        None => String::new(),
    };
    let default_orderby = format!("{time_column} DESC");
    let orderby_raw = config
        .and_then(|config| config.order_by)
        .unwrap_or(default_orderby.as_str());
    let orderby = sql_string_literal(orderby_raw);
    let interval = match config.and_then(|config| config.after) {
        Some(after) => after.to_string(),
        None => chunk_interval.to_interval_string(),
    };
    // 幂等跳过检查用的期望参数数组：与 timescaledb_information.compression_settings
    // 视图逐列聚合形态（attname 数组）比对。方向词（ASC/DESC）不纳入比对——视图
    // 暴露的是列名，改方向不改列的场景可忽略（列名/segmentby 变更才是真实重配
    // 场景）；视图查询失败（旧版 TimescaleDB 无此视图）走原有 EXCEPTION 降级。
    let expected_segmentby_array =
        expected_name_array_literal(effective_segmentby, false);
    let expected_orderby_array = expected_name_array_literal(Some(orderby_raw), true);

    Some(format!(
        "DO $ormer_columnstore$\n\
         DECLARE\n\
         \x20   v_enabled boolean;\n\
         \x20   v_seg name[];\n\
         \x20   v_ord name[];\n\
         BEGIN\n\
         \x20   -- 维护动作短锁等待：迁移遇长事务持锁时快速失败走 EXCEPTION 降级\n\
         \x20   -- （列存是纯存储优化，失败不影响功能正确性，下轮迁移重试），\n\
         \x20   -- 避免排队 ACCESS EXCLUSIVE 头阻塞同库其他查询（2026-11-17 jxgc）\n\
         \x20   PERFORM set_config('lock_timeout', '2s', true);\n\
         \x20   -- 幂等跳过检查：已是列存且 segmentby/orderby 列名一致则直接返回。\n\
         \x20   -- PG 对 reloptions SET 无 no-op 检测，参数完全一致也取 ACCESS\n\
         \x20   -- EXCLUSIVE，此前每次启动迁移都会重跑并挡死同库长事务。\n\
         \x20   SELECT h.compression_enabled,\n\
         \x20          COALESCE((SELECT array_agg(s.attname ORDER BY s.segmentby_column_index)\n\
         \x20                      FROM timescaledb_information.compression_settings s\n\
         \x20                     WHERE s.hypertable_schema = {schema_lit}\n\
         \x20                       AND s.hypertable_name = {table_lit}\n\
         \x20                       AND s.segmentby_column_index IS NOT NULL), ARRAY[]::name[]),\n\
         \x20          COALESCE((SELECT array_agg(o.attname ORDER BY o.orderby_column_index)\n\
         \x20                      FROM timescaledb_information.compression_settings o\n\
         \x20                     WHERE o.hypertable_schema = {schema_lit}\n\
         \x20                       AND o.hypertable_name = {table_lit}\n\
         \x20                       AND o.orderby_column_index IS NOT NULL), ARRAY[]::name[])\n\
         \x20     INTO v_enabled, v_seg, v_ord\n\
         \x20     FROM timescaledb_information.hypertables h\n\
         \x20    WHERE h.hypertable_schema = {schema_lit}\n\
         \x20      AND h.hypertable_name = {table_lit};\n\
         \x20   IF v_enabled AND v_seg = {expected_segmentby_array} AND v_ord = {expected_orderby_array} THEN\n\
         \x20       RETURN;\n\
         \x20   END IF;\n\
         \x20   ALTER TABLE {qualified} SET (timescaledb.columnstore = TRUE, timescaledb.segmentby = {segmentby}, timescaledb.orderby = {orderby});\n\
         \x20   CALL add_columnstore_policy({regclass}, after => INTERVAL '{interval}', if_not_exists => TRUE);\n\
         EXCEPTION\n\
         \x20   WHEN OTHERS THEN\n\
         \x20       BEGIN\n\
         \x20           ALTER TABLE {qualified} SET (timescaledb.compress = TRUE, {legacy_segmentby}timescaledb.compress_orderby = {orderby});\n\
         \x20           SELECT add_compression_policy({regclass}, compress_after => INTERVAL '{interval}', if_not_exists => TRUE);\n\
         \x20       EXCEPTION WHEN OTHERS THEN NULL;\n\
         \x20       END;\n\
         END\n\
         $ormer_columnstore$;",
        schema_lit = sql_string_literal(schema),
        table_lit = sql_string_literal(table_name),
        expected_segmentby_array = expected_segmentby_array,
        expected_orderby_array = expected_orderby_array,
    ))
}

/// 幂等跳过检查的期望数组字面量：把 `segmentby`/`orderby` 配置串（逗号分隔，
/// orderby 项可带 ASC/DESC 方向词）拆成列名数组，形如 `ARRAY['a', 'b']::name[]`；
/// 空配置生成 `ARRAY[]::name[]`。方向词仅用于剥离，不参与比对（见上注）。
fn expected_name_array_literal(raw: Option<&str>, strip_direction: bool) -> String {
    let items: Vec<String> = raw
        .unwrap_or("")
        .split(',')
        .map(|part| part.trim())
        .filter(|part| !part.is_empty())
        .map(|part| match part.split_whitespace().collect::<Vec<_>>().as_slice() {
            [name, dir] if strip_direction && (dir.eq_ignore_ascii_case("asc") || dir.eq_ignore_ascii_case("desc")) => {
                (*name).to_string()
            }
            _ => part.to_string(),
        })
        .map(|name| sql_string_literal(&name))
        .collect();
    format!("ARRAY[{}]::name[]", items.join(", "))
}

/// 为已存在的路由子表补挂列存压缩（自适应）：旧版本 ormer 或外部创建的
/// 子表没有压缩属性，首次写入触达时按幂等 DO 块补齐；进程级缓存保证每个
/// 子表每进程只处理一次。
async fn ensure_existing_columnstore<T: crate::model::Model>(
    client: &tokio_postgres::Client,
    db_type: DbType,
    table: &str,
) -> crate::Result<()> {
    if columnstore_ensured(db_type, table) {
        return Ok(());
    }
    if let Some(columnstore_sql) = hypertable_columnstore_sql::<T>(db_type, table) {
        // DO 块内部已吞掉"后端不支持"类错误，这里只会传播连接级错误。
        traced_pg_execute_empty(client, &columnstore_sql).await?;
    }
    mark_columnstore_ensured(db_type, table);
    Ok(())
}

impl Database {
    /// migrate_table 用的列存补挂入口：路由子表（旧版本 ormer 或外部创建的
    /// 子表没有压缩属性，迁移作为全量对账入口也必须补齐）与声明
    /// `#[columnstore]` 的存量超表（由迁移自动补挂列存）共用（与写入触达
    /// `ensure_routed_table_on_client` 同一幂等 DO 块与进程级缓存；
    /// `hypertable_columnstore_sql` 对无 route 无 columnstore 声明的模型返回
    /// None，调用方不受影响）。
    pub(crate) async fn ensure_existing_columnstore_for_model<T: crate::model::Model>(
        &self,
        table: &str,
    ) -> crate::Result<()> {
        ensure_existing_columnstore::<T>(&self.client, self.db_type, table).await
    }
}

pub struct CreateTableExecutor<'a, T: crate::model::Model> {
    client: &'a tokio_postgres::Client,
    db_type: DbType,
    table_name: Option<String>,
    /// 路由子表建表标记：DDL 序列尾部追加 TimescaleDB 列存压缩 DO 块
    /// （仅 PG 且模型同时声明 route key 与 `#[hypertable]` 时生效，见
    /// `hypertable_columnstore_sql`）。基础表建表不带该步骤；声明
    /// `#[columnstore]` 的超表无需该标记，to_sql 会按模型声明自行追加。
    route_columnstore: bool,
    _marker: std::marker::PhantomData<T>,
}

impl<'a, T: crate::model::Model> CreateTableExecutor<'a, T> {
    pub fn with_table_name(mut self, table_name: &str) -> Self {
        self.table_name = Some(table_name.to_string());
        self
    }

    /// 标记为路由子表建表（拆表写入路径与迁移重建路径使用）：DDL 序列尾部
    /// 追加列存压缩与自动压缩策略，幂等且在后端不支持时静默跳过。
    pub fn with_route_columnstore(mut self) -> Self {
        self.route_columnstore = true;
        self
    }

    pub fn to_sql(&self) -> crate::Result<SqlStatement> {
        let table_name = self.table_name.as_deref().unwrap_or(T::TABLE_NAME);
        let mut statements = Vec::new();

        // schema 限定的表依赖目标 schema 已存在，缺失时 CREATE TABLE 直接
        // 报错；建表流程最前面补一条幂等的 CREATE SCHEMA IF NOT EXISTS。
        if let Some(create_schema_sql) = create_schema_sql_if_qualified(self.db_type, table_name) {
            statements.push(SingleSqlStatement::new(create_schema_sql, Vec::new()));
        }

        // 超表模型依赖 TimescaleDB 扩展：建超表前幂等确保扩展存在，避免
        // 全新实例上 create_hypertable 因扩展缺失直接失败。
        if !self.db_type.is_questdb() && T::hypertable_info().is_some() {
            statements.push(SingleSqlStatement::new(
                "CREATE EXTENSION IF NOT EXISTS timescaledb",
                Vec::new(),
            ));
        }

        if !self.db_type.is_questdb() {
            for column in T::COLUMN_SCHEMA.iter() {
                if let Some(variants) = column.enum_variants {
                    let enum_name = to_snake_case(column.rust_type);
                    let variants_str = variants
                        .iter()
                        .map(|v| format!("'{}'", v))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let create_enum_sql = format!(
                        "DO $$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_type WHERE typname = '{}') THEN CREATE TYPE {} AS ENUM ({}); END IF; END $$",
                        enum_name, enum_name, variants_str
                    );
                    statements.push(SingleSqlStatement::new(create_enum_sql, Vec::new()));
                }
            }
        }

        let create_sql = crate::generate_create_table_sql_with_name::<T>(
            self.db_type,
            self.table_name.as_deref(),
        )?;

        let sql_parts: Vec<&str> = create_sql.split(';').collect();
        let first_part = sql_parts[0].trim();
        if !first_part.is_empty() {
            statements.push(SingleSqlStatement::new(first_part, Vec::new()));
        }

        for sql_part in sql_parts.iter().skip(1) {
            let sql_part = sql_part.trim();
            if sql_part.is_empty() {
                continue;
            }
            statements.push(SingleSqlStatement::new(sql_part, Vec::new()));
        }

        if !self.db_type.is_questdb()
            && let Some((time_column, chunk_interval)) = T::hypertable_info()
        {
            let interval_str = chunk_interval.to_interval_string();
            // create_default_indexes => FALSE：TimescaleDB 默认会额外创建
            // 时间列/分区列组合的默认索引，导致实际索引集合与模型声明不一致；
            // 关闭后表结构完全由模型声明决定（主键 + #[index]）。
            let space_infos = T::hypertable_space_infos();
            let hypertable_sql =
                if let Some((first_space, partitions)) = space_infos.first() {
                    format!(
                        "SELECT create_hypertable('{}', '{}', chunk_time_interval => INTERVAL '{}', partitioning_column => '{}', number_partitions => {}, if_not_exists => TRUE, migrate_data => TRUE, create_default_indexes => FALSE)",
                        table_name, time_column, interval_str, first_space, partitions
                    )
                } else {
                    format!(
                        "SELECT create_hypertable('{}', '{}', chunk_time_interval => INTERVAL '{}', if_not_exists => TRUE, migrate_data => TRUE, create_default_indexes => FALSE)",
                        table_name, time_column, interval_str
                    )
                };
            statements.push(SingleSqlStatement::new(hypertable_sql, Vec::new()));
            // 首个空间分区列走 create_hypertable 的 partitioning_column，其余列按
            // 声明顺序用 add_dimension 追加（TimescaleDB 要求 add_dimension 在空表
            // 上执行，刚建好的表天然满足）。
            for (space_column, partitions) in space_infos.iter().skip(1) {
                statements.push(SingleSqlStatement::new(
                    format!(
                        "SELECT add_dimension('{}', '{}', number_partitions => {}, if_not_exists => TRUE)",
                        table_name, space_column, partitions
                    ),
                    Vec::new(),
                ));
            }
        }

        // 列存收尾：路由子表（route_columnstore 标记）或声明 #[columnstore] 的
        // 任意超表，都在 create_hypertable 之后追加列存压缩 DO 块（幂等；DO 块
        // 内部吞掉后端不支持类错误，hypertable_columnstore_sql 已内置 PG-only
        // 与时间列存在性检查，非超表/非 PG 返回 None）。
        if (self.route_columnstore || T::hypertable_columnstore_config().is_some())
            && let Some(columnstore_sql) = hypertable_columnstore_sql::<T>(self.db_type, table_name)
        {
            statements.push(SingleSqlStatement::new(columnstore_sql, Vec::new()));
        }

        Ok(SqlStatement::batch(self.db_type, statements))
    }

    pub async fn execute(self) -> crate::Result<()> {
        <Self as SqlExecutor>::execute(self).await
    }
}

impl<'a, T: crate::model::Model> SqlExecutor for CreateTableExecutor<'a, T> {
    type Output = ();

    fn to_sql(&self) -> crate::Result<SqlStatement> {
        CreateTableExecutor::to_sql(self)
    }

    async fn execute_with_sql(self, sql: SqlStatement) -> crate::Result<Self::Output> {
        for statement in sql.statements {
            let statement_sql = questdb_nonce_sql(self.db_type, &statement.sql);
            traced_pg_execute_empty(self.client, statement_sql.as_ref()).await?;
        }
        mark_schema_ensured(
            self.db_type,
            self.table_name.as_deref().unwrap_or(T::TABLE_NAME),
        );
        Ok(())
    }
}

/// 删除表执行器
pub struct DropTableExecutor<'a, T: crate::model::WritableModel> {
    client: &'a tokio_postgres::Client,
    db_type: DbType,
    /// TimescaleDB/PG 拆表路由值（`route_table` / `with_table_route` 注入）。
    table_route: crate::model::TableRoute,
    _marker: std::marker::PhantomData<T>,
}

impl<'a, T: crate::model::WritableModel> DropTableExecutor<'a, T> {
    /// 设置拆表路由键值（渲染 `{表名}_{路由值}` 子表名）。
    pub fn route_table(
        mut self,
        key: impl Into<String>,
        value: impl crate::model::TableRouteValue,
    ) -> Self {
        self.table_route.insert(key, value);
        self
    }

    /// 合并拆表路由（已有同名字段值不被覆盖）。
    pub fn with_table_route(mut self, route: crate::model::TableRoute) -> Self {
        self.table_route.merge_missing(route);
        self
    }

    pub fn to_sql(&self) -> crate::Result<SqlStatement> {
        Ok(SqlStatement::single(
            self.db_type,
            format!(
                "DROP TABLE IF EXISTS {}{}",
                common_helpers::quote_routed_table_name::<T>(self.db_type, &self.table_route)?,
                if self.db_type.is_questdb() {
                    ""
                } else {
                    " CASCADE"
                }
            ),
            Vec::new(),
        ))
    }

    pub async fn execute(self) -> crate::Result<()> {
        <Self as SqlExecutor>::execute(self).await
    }
}

impl<'a, T: crate::model::WritableModel> SqlExecutor for DropTableExecutor<'a, T> {
    type Output = ();

    fn to_sql(&self) -> crate::Result<SqlStatement> {
        DropTableExecutor::to_sql(self)
    }

    async fn execute_with_sql(self, sql: SqlStatement) -> crate::Result<Self::Output> {
        for statement in sql.statements {
            let statement_sql = questdb_nonce_sql(self.db_type, &statement.sql);
            traced_pg_execute_empty(self.client, statement_sql.as_ref()).await?;
        }
        Ok(())
    }
}

/// 清空表执行器：生成 `TRUNCATE TABLE t`，PostgreSQL 与 QuestDB 通用。
///
/// QuestDB 原生支持 `TRUNCATE TABLE`，是不支持行级 DELETE 的替代清空手段。
pub struct TruncateTableExecutor<'a, T: crate::model::WritableModel> {
    client: &'a tokio_postgres::Client,
    db_type: DbType,
    /// TimescaleDB/PG 拆表路由值（`route_table` / `with_table_route` 注入）。
    table_route: crate::model::TableRoute,
    _marker: std::marker::PhantomData<T>,
}

impl<'a, T: crate::model::WritableModel> TruncateTableExecutor<'a, T> {
    /// 设置拆表路由键值（渲染 `{表名}_{路由值}` 子表名）。
    pub fn route_table(
        mut self,
        key: impl Into<String>,
        value: impl crate::model::TableRouteValue,
    ) -> Self {
        self.table_route.insert(key, value);
        self
    }

    /// 合并拆表路由（已有同名字段值不被覆盖）。
    pub fn with_table_route(mut self, route: crate::model::TableRoute) -> Self {
        self.table_route.merge_missing(route);
        self
    }

    pub fn to_sql(&self) -> crate::Result<SqlStatement> {
        Ok(SqlStatement::single(
            self.db_type,
            format!(
                "TRUNCATE TABLE {}",
                common_helpers::quote_routed_table_name::<T>(self.db_type, &self.table_route)?
            ),
            Vec::new(),
        ))
    }

    pub async fn execute(self) -> crate::Result<()> {
        <Self as SqlExecutor>::execute(self).await
    }
}

impl<'a, T: crate::model::WritableModel> SqlExecutor for TruncateTableExecutor<'a, T> {
    type Output = ();

    fn to_sql(&self) -> crate::Result<SqlStatement> {
        TruncateTableExecutor::to_sql(self)
    }

    async fn execute_with_sql(self, sql: SqlStatement) -> crate::Result<Self::Output> {
        for statement in sql.statements {
            let statement_sql = questdb_nonce_sql(self.db_type, &statement.sql);
            traced_pg_execute_empty(self.client, statement_sql.as_ref()).await?;
        }
        Ok(())
    }
}

/// 插入执行器
///
/// 自增主键回填约定（跨后端统一）：仅单行插入时 `execute()` 返回的 id 有
/// 明确语义；批量插入多条时本后端取 RETURNING 首行 id（MySQL/SQLite 取
/// 最后一条插入语句的值），均不应依赖批量插入返回的 id。
pub struct InsertExecutor<'a, I: crate::model::Insertable> {
    db: &'a Database,
    models: I,
    conflict: Option<InsertConflict>,
    _marker: std::marker::PhantomData<I::Model>,
}

impl_insert_conflict_methods!(InsertExecutor, with_conflict);

impl<'a, I: crate::model::Insertable + Send + Sync> InsertExecutor<'a, I> {
    /// 运行时后端类型（PostgreSQL 或复用本连接的 QuestDB），供统一层能力门控使用。
    pub(crate) fn db_type(&self) -> DbType {
        self.db.db_type()
    }

    pub fn to_sql(&self) -> crate::Result<SqlStatement> {
        let refs = self.models.as_refs();
        let db_type = self.db.db_type();
        // 能力矩阵按运行时 db_type 判定：QuestDB 复用本连接，insert_conflict /
        // auto_increment 均为 false，PostgreSQL 直接放行。
        if !crate::Capabilities::of(db_type).insert_conflict && self.conflict.is_some() {
            return Err(crate::OrmerError::UnsupportedFeature {
                backend: db_type,
                feature: "insert conflict handling",
            });
        }
        ensure_auto_increment_supported::<I::Model>(db_type)?;
        if refs.is_empty() {
            return Ok(SqlStatement::batch(DbType::PostgreSQL, Vec::new()));
        }

        if common_helpers::auto_increment_column::<I::Model>().is_some() {
            return pg_auto_increment_returning_batch::<I::Model>(&refs, self.conflict.as_ref());
        }

        let statements = common_helpers::build_insert_statements_with_conflict::<I::Model>(
            DbType::PostgreSQL,
            &refs,
            self.conflict.as_ref(),
        )?;

        Ok(SqlStatement::batch(
            DbType::PostgreSQL,
            statements
                .into_iter()
                .map(|statement| {
                    let rust_types = pg_insert_param_rust_types::<I::Model>(
                        statement.row_count,
                        self.conflict.as_ref(),
                    );
                    SingleSqlStatement::new(statement.sql, statement.params)
                        .with_param_rust_types(rust_types)
                })
                .collect(),
        ))
    }

    /// 执行插入并返回插入的行数据（PostgreSQL RETURNING 支持）
    pub async fn returning(mut self) -> crate::Result<Vec<I::Model>> {
        // 能力矩阵：QuestDB 连接 dml_returning=false（统一层已先行拦截，此处
        // 为直接使用后端 API 的防线）。
        crate::Capabilities::ensure(
            self.db.db_type(),
            |caps| caps.dml_returning,
            "DML RETURNING",
        )?;
        let hook_ctx = HookContext::new(HookOperation::Insert);
        self.models.run_before_insert(hook_ctx).await?;
        {
            let refs = self.models.as_refs();
            let routed = common_helpers::routed_insert_table_name::<I::Model>(
                DbType::PostgreSQL,
                &refs,
            )?;
            self.db.ensure_routed_table::<I::Model>(&routed).await?;
        }
        let mut sql = self.to_sql()?;
        if sql.statements.is_empty() {
            return Ok(Vec::new());
        }
        let mut results = Vec::new();
        for statement in &mut sql.statements {
            if let Some((prefix, _)) = statement.sql.split_once(" RETURNING ") {
                statement.sql = format!("{prefix} RETURNING *");
            } else {
                statement.sql = format!("{} RETURNING *", statement.sql);
            }

            let params = values_to_params_with_types(
                &statement.params,
                statement.param_rust_types.as_deref().unwrap_or(&[]),
            )?;
            let param_refs = pg_param_refs(&params);
            let rows = self.db.client.query(&statement.sql, &param_refs).await?;
            for row in rows {
                let model = pg_decode_returning_model_from_row::<I::Model>(&row)?;
                results.push(model);
            }
        }

        self.models.run_after_insert(hook_ctx).await?;
        Ok(results)
    }

    /// 执行插入并返回自增主键。
    ///
    /// 自增主键回填约定（跨后端统一）：仅单行插入时返回的 id 有明确语义；
    /// 批量插入多条时本后端取 RETURNING 首行 id（MySQL/SQLite 取最后一条
    /// 插入语句的值），均不应依赖批量插入返回的 id。
    pub async fn execute(mut self) -> crate::Result<<I::Model as Model>::AutoIncrementKeyType> {
        // 能力矩阵：copy=false 的连接（QuestDB）不走 COPY FROM STDIN 快速通道。
        let use_copy = crate::Capabilities::of(self.db.db_type()).copy && {
            let refs = self.models.as_refs();
            pg_should_use_copy_insert::<I::Model>(&refs, self.conflict.as_ref())
        };
        if !use_copy {
            return <Self as SqlExecutor>::execute(self).await;
        }

        let hook_ctx = HookContext::new(HookOperation::Insert);
        self.models.run_before_insert(hook_ctx).await?;
        let refs = self.models.as_refs();
        {
            let routed = common_helpers::routed_insert_table_name::<I::Model>(
                DbType::PostgreSQL,
                &refs,
            )?;
            self.db.ensure_routed_table::<I::Model>(&routed).await?;
        }

        if pg_try_copy_insert::<I::Model>(&self.db.client, &refs).await? {
            self.models.run_after_insert(hook_ctx).await?;
            return Ok(<I::Model as Model>::AutoIncrementKeyType::default());
        }

        let sql = self.to_sql()?;
        for statement in &sql.statements {
            let rust_types = statement.param_rust_types.as_deref().unwrap_or(&[]);
            pg_execute_with_types(
                &self.db.client,
                &statement.sql,
                &statement.params,
                rust_types,
            )
            .await?;
        }
        self.models.run_after_insert(hook_ctx).await?;
        Ok(<I::Model as Model>::AutoIncrementKeyType::default())
    }
}

impl<'a, I: crate::model::Insertable + Send + Sync> SqlExecutor for InsertExecutor<'a, I> {
    type Output = <I::Model as Model>::AutoIncrementKeyType;

    fn to_sql(&self) -> crate::Result<SqlStatement> {
        InsertExecutor::to_sql(self)
    }

    async fn execute_with_sql(mut self, sql: SqlStatement) -> crate::Result<Self::Output> {
        ensure_auto_increment_supported::<I::Model>(self.db.db_type())?;
        if sql.statements.is_empty() {
            return Ok(<I::Model as Model>::AutoIncrementKeyType::default());
        }

        let hook_ctx = HookContext::new(HookOperation::Insert);
        self.models.run_before_insert(hook_ctx).await?;
        {
            let refs = self.models.as_refs();
            let routed = common_helpers::routed_insert_table_name::<I::Model>(
                DbType::PostgreSQL,
                &refs,
            )?;
            self.db.ensure_routed_table::<I::Model>(&routed).await?;
        }

        let has_auto_increment = I::Model::COLUMN_SCHEMA.iter().any(|c| c.is_auto_increment);
        let result = if has_auto_increment {
            // 自增主键回填约定：仅单行插入时 id 有明确语义；批量插入取
            // RETURNING 首行（与其他后端一致，不保证批量返回 id）。
            // QuestDB + 自增列已在函数入口拒绝，此分支只服务 PostgreSQL。
            let statement = &sql.statements[0];
            let rust_types = statement.param_rust_types.as_deref().unwrap_or(&[]);
            let rows = pg_query_with_types(
                &self.db.client,
                &statement.sql,
                &statement.params,
                rust_types,
            )
            .await?;
            let row = match rows.first() {
                Some(row) => row,
                None => return Ok(Self::Output::default()),
            };
            let id: i64 = match *row.columns()[0].type_() {
                Type::INT2 => row.try_get::<_, i16>(0)? as i64,
                Type::INT4 => row.try_get::<_, i32>(0)? as i64,
                Type::INT8 => row.try_get::<_, i64>(0)?,
                _ => {
                    return Err(crate::ormer_error!(
                        "Unexpected column type for auto-increment key: {}",
                        row.columns()[0].type_()
                    ));
                }
            };
            common_helpers::convert_auto_increment_key::<Self::Output>(id)
        } else {
            for statement in &sql.statements {
                let statement_sql = questdb_nonce_sql(self.db.db_type(), &statement.sql);
                let rust_types = statement.param_rust_types.as_deref().unwrap_or(&[]);
                pg_execute_with_types(
                    &self.db.client,
                    statement_sql.as_ref(),
                    &statement.params,
                    rust_types,
                )
                .await?;
            }
            Ok(Self::Output::default())
        }?;

        self.models.run_after_insert(hook_ctx).await?;
        Ok(result)
    }
}

pub struct InsertPartialExecutor<'a, T: Model> {
    db: &'a Database,
    assignments: Vec<InsertAssignment>,
    source_table: Option<&'static str>,
    /// TimescaleDB/PG 拆表路由值（`route_table` / `with_table_route` 注入）。
    table_route: crate::model::TableRoute,
    _marker: PhantomData<T>,
}

impl<'a, T: Model> InsertPartialExecutor<'a, T> {
    /// 设置拆表路由键值（渲染 `{表名}_{路由值}` 子表名）。
    pub fn route_table(
        mut self,
        key: impl Into<String>,
        value: impl crate::model::TableRouteValue,
    ) -> Self {
        self.table_route.insert(key, value);
        self
    }

    /// 合并拆表路由（已有同名字段值不被覆盖）。
    pub fn with_table_route(mut self, route: crate::model::TableRoute) -> Self {
        self.table_route.merge_missing(route);
        self
    }

    fn with_assignments(mut self, assignments: Vec<InsertAssignment>) -> Self {
        self.assignments.extend(assignments);
        self
    }

    fn with_source_table(mut self, source_table: &'static str) -> Self {
        self.source_table = Some(source_table);
        self
    }

    pub fn set<F, A>(mut self, f: F) -> Self
    where
        F: FnOnce(T::Where) -> A,
        A: IntoInsertAssignment<T>,
    {
        self.assignments
            .push(f(T::Where::default()).into_insert_assignment());
        self
    }

    pub fn default<F, C>(mut self, f: F) -> Self
    where
        F: FnOnce(T::Where) -> C,
        C: IntoInsertDefaultColumn<T>,
    {
        self.assignments.push(InsertAssignment::default(
            f(T::Where::default()).into_insert_default_column(),
        ));
        self
    }

    pub fn to_sql(&self) -> crate::Result<SqlStatement> {
        ensure_auto_increment_supported::<T>(self.db.db_type())?;
        common_helpers::validate_insert_model_table::<T>(DbType::PostgreSQL, self.source_table)?;
        let table_name =
            crate::model::routed_model_table_name_for_db::<T>(DbType::PostgreSQL, &self.table_route)?;
        let statement =
            common_helpers::build_partial_insert_statement_with_auto_increment_returning_for_table::<T>(
                DbType::PostgreSQL,
                &self.assignments,
                &table_name,
            )?;
        Ok(SqlStatement::batch(
            DbType::PostgreSQL,
            vec![
                SingleSqlStatement::new(statement.sql, statement.params)
                    .with_param_rust_types(statement.param_rust_types),
            ],
        ))
    }

    /// 执行插入并返回自增主键。
    ///
    /// 自增主键回填约定（跨后端统一）：仅单行插入时返回的 id 有明确语义，
    /// 不应依赖批量插入返回的 id。
    pub async fn execute(self) -> crate::Result<<T as Model>::AutoIncrementKeyType>
    where
        T: Send + Sync,
    {
        <Self as SqlExecutor>::execute(self).await
    }
}

impl<'a, T: Model + Send + Sync> SqlExecutor for InsertPartialExecutor<'a, T> {
    type Output = <T as Model>::AutoIncrementKeyType;

    fn to_sql(&self) -> crate::Result<SqlStatement> {
        InsertPartialExecutor::to_sql(self)
    }

    async fn execute_with_sql(self, sql: SqlStatement) -> crate::Result<Self::Output> {
        ensure_auto_increment_supported::<T>(self.db.db_type())?;
        if sql.statements.is_empty() {
            return Ok(<T as Model>::AutoIncrementKeyType::default());
        }

        let routed = crate::model::routed_model_table_name_for_db::<T>(
            DbType::PostgreSQL,
            &self.table_route,
        )?;
        self.db.ensure_routed_table::<T>(&routed).await?;

        let statement = &sql.statements[0];
        let rust_types = statement.param_rust_types.as_deref().unwrap_or(&[]);
        let result = if T::COLUMN_SCHEMA.iter().any(|c| c.is_auto_increment) {
            let rows = pg_query_with_types(
                &self.db.client,
                &statement.sql,
                &statement.params,
                rust_types,
            )
            .await?;
            let row = match rows.first() {
                Some(row) => row,
                None => return Ok(Self::Output::default()),
            };
            let id: i64 = match *row.columns()[0].type_() {
                Type::INT2 => row.try_get::<_, i16>(0)? as i64,
                Type::INT4 => row.try_get::<_, i32>(0)? as i64,
                Type::INT8 => row.try_get::<_, i64>(0)?,
                _ => {
                    return Err(crate::ormer_error!(
                        "Unexpected column type for auto-increment key: {}",
                        row.columns()[0].type_()
                    ));
                }
            };
            common_helpers::convert_auto_increment_key::<Self::Output>(id)
        } else {
            let statement_sql = questdb_nonce_sql(self.db.db_type(), &statement.sql);
            pg_execute_with_types(
                &self.db.client,
                statement_sql.as_ref(),
                &statement.params,
                rust_types,
            )
            .await?;
            Ok(Self::Output::default())
        }?;

        Ok(result)
    }
}

/// 插入或更新执行器
pub struct InsertOrUpdateExecutor<'a, I: crate::model::Insertable> {
    db: &'a Database,
    models: I,
    _marker: std::marker::PhantomData<I::Model>,
}

impl<'a, I: crate::model::Insertable + Send + Sync> InsertOrUpdateExecutor<'a, I> {
    pub fn to_sql(&self) -> crate::Result<SqlStatement> {
        // 能力矩阵：QuestDB 连接 insert_conflict=false（统一层已先行拦截，
        // 此处为直接使用后端 API 的防线）。
        crate::Capabilities::ensure(
            self.db.db_type(),
            |caps| caps.insert_conflict,
            "insert conflict handling",
        )?;
        let refs = self.models.as_refs();
        if refs.is_empty() {
            return Ok(SqlStatement::batch(DbType::PostgreSQL, Vec::new()));
        }

        // 与事务版一致：自增主键已设置的行携带主键冲突更新，未设置的行由序列生成；
        // TimescaleDB/PG 拆表模型写入路由子表
        let routed = common_helpers::routed_insert_table_name::<I::Model>(
            DbType::PostgreSQL,
            &refs,
        )?;
        let statements =
            common_helpers::build_auto_increment_aware_upsert_statements::<I::Model>(
                DbType::PostgreSQL,
                "INSERT INTO",
                &routed,
                &refs,
                |sql, columns| common_helpers::append_standard_upsert_clause::<I::Model>(DbType::PostgreSQL, sql, columns),
            )?;

        Ok(SqlStatement::batch(
            DbType::PostgreSQL,
            statements
                .into_iter()
                .map(|statement| {
                    let rust_types = pg_upsert_param_rust_types::<I::Model>(
                        statement.row_count,
                        &statement.columns,
                    );
                    SingleSqlStatement::new(statement.sql, statement.params)
                        .with_param_rust_types(rust_types)
                })
                .collect(),
        ))
    }

    pub async fn execute(self) -> crate::Result<()> {
        <Self as SqlExecutor>::execute(self).await
    }
}

impl<'a, I: crate::model::Insertable + Send + Sync> SqlExecutor for InsertOrUpdateExecutor<'a, I> {
    type Output = ();

    fn to_sql(&self) -> crate::Result<SqlStatement> {
        InsertOrUpdateExecutor::to_sql(self)
    }

    async fn execute_with_sql(mut self, sql: SqlStatement) -> crate::Result<Self::Output> {
        let hook_ctx = HookContext::new(HookOperation::Insert);
        self.models.run_before_insert(hook_ctx).await?;
        {
            let refs = self.models.as_refs();
            if !refs.is_empty() {
                let routed = common_helpers::routed_insert_table_name::<I::Model>(
                    DbType::PostgreSQL,
                    &refs,
                )?;
                self.db.ensure_routed_table::<I::Model>(&routed).await?;
            }
        }
        for statement in sql.statements {
            let rust_types = statement.param_rust_types.as_deref().unwrap_or(&[]);
            pg_execute_with_types(
                &self.db.client,
                &statement.sql,
                &statement.params,
                rust_types,
            )
            .await?;
        }
        self.models.run_after_insert(hook_ctx).await?;
        Ok(())
    }
}

/// 插入或忽略执行器
pub struct InsertOrIgnoreExecutor<'a, I: crate::model::Insertable> {
    db: &'a Database,
    models: I,
    _marker: std::marker::PhantomData<I::Model>,
}

impl<'a, I: crate::model::Insertable + Send + Sync> InsertOrIgnoreExecutor<'a, I> {
    pub fn to_sql(&self) -> crate::Result<SqlStatement> {
        // 能力矩阵：QuestDB 连接 insert_ignore=false（统一层已先行拦截，
        // 此处为直接使用后端 API 的防线）。
        crate::Capabilities::ensure(self.db.db_type(), |caps| caps.insert_ignore, "insert ignore")?;
        let refs = self.models.as_refs();
        if refs.is_empty() {
            return Ok(SqlStatement::batch(DbType::PostgreSQL, Vec::new()));
        }

        // 按绑定参数上限分块（与 execute 路径同源），参数类型按块内行数推导；
        // TimescaleDB/PG 拆表模型写入路由子表
        let routed = common_helpers::routed_insert_table_name::<I::Model>(
            DbType::PostgreSQL,
            &refs,
        )?;
        let statements = build_pg_insert_or_ignore_statements::<I::Model>(&routed, &refs)?;

        Ok(SqlStatement::batch(
            DbType::PostgreSQL,
            statements
                .into_iter()
                .map(|statement| {
                    let rust_types = pg_upsert_param_rust_types::<I::Model>(
                        statement.row_count,
                        &I::Model::insert_columns(),
                    );
                    SingleSqlStatement::new(statement.sql, statement.params)
                        .with_param_rust_types(rust_types)
                })
                .collect(),
        ))
    }

    pub async fn execute(self) -> crate::Result<()> {
        <Self as SqlExecutor>::execute(self).await
    }
}

impl<'a, I: crate::model::Insertable + Send + Sync> SqlExecutor for InsertOrIgnoreExecutor<'a, I> {
    type Output = ();

    fn to_sql(&self) -> crate::Result<SqlStatement> {
        InsertOrIgnoreExecutor::to_sql(self)
    }

    async fn execute_with_sql(mut self, sql: SqlStatement) -> crate::Result<Self::Output> {
        let hook_ctx = HookContext::new(HookOperation::Insert);
        self.models.run_before_insert(hook_ctx).await?;
        {
            let refs = self.models.as_refs();
            if !refs.is_empty() {
                let routed = common_helpers::routed_insert_table_name::<I::Model>(
                    DbType::PostgreSQL,
                    &refs,
                )?;
                self.db.ensure_routed_table::<I::Model>(&routed).await?;
            }
        }
        for statement in sql.statements {
            let rust_types = statement.param_rust_types.as_deref().unwrap_or(&[]);
            pg_execute_with_types(
                &self.db.client,
                &statement.sql,
                &statement.params,
                rust_types,
            )
            .await?;
        }
        self.models.run_after_insert(hook_ctx).await?;
        Ok(())
    }
}

impl Database {
    /// drop_database 遇 55006（库仍被占用）的退避重试窗口：TimescaleDB
    /// 后台 worker 的退出滞后于 WITH (FORCE) 的等待时需留足余量。窗口须
    /// 小于消费方的操作超时（robot db.rs 的 30s）。
    const DROP_DATABASE_55006_RETRY_WINDOW_SECS: u64 = 25;

    /// Connect through the PostgreSQL wire protocol.
    pub(crate) fn db_type(&self) -> DbType {
        self.db_type
    }

    pub async fn connect(db_type: super::DbType, connection_string: &str) -> crate::Result<Self> {
        // 先解析为 Config 再连接：Database 保存该配置，`apply_extension`
        // 需要克隆改写目标库后另开连接（等效于 tokio_postgres::connect 的
        // 内部路径，连接行为不变）。
        let connect_config: tokio_postgres::Config = connection_string.parse()?;
        let (client, connection) = connect_config.connect(NoTls).trace().await?;

        // 在后台运行连接
        tokio::spawn(async move {
            if let Err(err) = connection
                .trace_for("tokio_postgres::Connection::poll")
                .await
            {
                eprintln!("[ormer] {err}");
            }
        });

        if !db_type.is_questdb() {
            // 将服务端消息级别设为 WARNING，过滤掉 NOTICE/INFO/LOG/DEBUG（如 "关系已存在, 跳过"）
            traced_pg_execute_empty(&client, "SET client_min_messages TO WARNING;").await?;
        }

        Ok(Self {
            client: PgClientHandle::Owned(std::sync::Arc::new(client)),
            pool: None,
            db_type,
            connect_config: Some(connect_config),
            timescaledb: std::sync::OnceLock::new(),
            routed_tables: tokio::sync::RwLock::new(std::collections::HashSet::new()),
        })
    }

    /// 写入前确保路由子表存在（TimescaleDB/PG 表名模板拆表）。
    ///
    /// 首次写入新路由值时按模型 DDL 自动 `CREATE TABLE IF NOT EXISTS` 子表
    /// （含枚举类型、hypertable 与索引），并以进程内缓存保证 DDL 只执行一次；
    /// 未路由（表名与基础表一致）时零开销。
    pub(crate) async fn ensure_routed_table<T: Model>(&self, table: &str) -> crate::Result<()> {
        if table == T::table_name_for_db(DbType::PostgreSQL) {
            return Ok(());
        }
        if self.routed_tables.read().await.contains(table) {
            return Ok(());
        }
        let mut existing = self.routed_tables.write().await;
        if existing.contains(table) {
            return Ok(());
        }
        ensure_routed_table_on_client::<T>(&self.client, self.db_type, table).await?;
        existing.insert(table.to_string());
        Ok(())
    }

    pub(crate) async fn db_first_tables(
        &self,
        schema: Option<&str>,
    ) -> crate::Result<Vec<DbFirstTable>> {
        // 保留硬编码：db-first 实体生成不在 Capabilities::schema_introspection
        // 覆盖范围内（该字段只门控 plan_table/migrate_table，QuestDB 为 true），
        // QuestDB 无 information_schema，此处按运行时 db_type 单独拒绝。
        if self.db_type.is_questdb() {
            return Err(crate::OrmerError::UnsupportedFeature {
                backend: self.db_type,
                feature: "db-first entity generation",
            });
        }
        let schema_name = schema.filter(|value| !value.is_empty()).unwrap_or("public");
        let rows = self
            .client
            .query(
                "SELECT table_schema, table_name \
                 FROM information_schema.tables \
                 WHERE table_type = 'BASE TABLE' AND table_schema = $1 \
                   AND table_name != $2 \
                 ORDER BY table_name",
                &[&schema_name, &crate::migration::MIGRATION_TABLE_NAME],
            )
            .trace()
            .await?;
        let mut tables = Vec::with_capacity(rows.len());
        for row in rows {
            let schema_name: String = row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;
            let table_name: String = row.try_get(1).trace_for("tokio_postgres::Row::try_get")?;
            tables.push(self.db_first_table(&schema_name, &table_name).await?);
        }
        Ok(tables)
    }

    async fn db_first_table(
        &self,
        schema_name: &str,
        table_name: &str,
    ) -> crate::Result<DbFirstTable> {
        Ok(DbFirstTable {
            schema: Some(schema_name.to_string()),
            name: table_name.to_string(),
            columns: self.db_first_columns(schema_name, table_name).await?,
            indexes: self.db_first_indexes(schema_name, table_name).await?,
            foreign_keys: self.db_first_foreign_keys(schema_name, table_name).await?,
        })
    }

    async fn db_first_columns(
        &self,
        schema_name: &str,
        table_name: &str,
    ) -> crate::Result<Vec<DbFirstColumn>> {
        let rows = self
            .client
            .query(
                "SELECT c.column_name, \
                        CASE WHEN c.data_type = 'ARRAY' THEN c.udt_name \
                             WHEN c.data_type = 'USER-DEFINED' THEN c.udt_name \
                             ELSE c.data_type END AS type_name, \
                        c.udt_name, c.udt_schema, c.is_nullable, c.column_default, c.is_identity, \
                        EXISTS (
                            SELECT 1
                            FROM information_schema.table_constraints tc
                            JOIN information_schema.key_column_usage kcu
                              ON tc.constraint_name = kcu.constraint_name
                             AND tc.table_schema = kcu.table_schema
                             AND tc.table_name = kcu.table_name
                            WHERE tc.constraint_type = 'PRIMARY KEY'
                              AND kcu.table_schema = c.table_schema
                              AND kcu.table_name = c.table_name
                              AND kcu.column_name = c.column_name
                        ) AS is_primary
                 FROM information_schema.columns c
                 WHERE c.table_schema = $1 AND c.table_name = $2
                 ORDER BY c.ordinal_position",
                &[&schema_name, &table_name],
            )
            .trace()
            .await?;
        let mut columns = Vec::with_capacity(rows.len());
        for row in rows {
            let name: String = row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;
            let type_name: String = row.try_get(1).trace_for("tokio_postgres::Row::try_get")?;
            let udt_name: String = row.try_get(2).trace_for("tokio_postgres::Row::try_get")?;
            // 枚举类型挂在类型自己的 schema（CREATE TYPE 不带限定时落在 search_path
            // 首位，通常为 public），不一定与表同 schema，必须按 udt_schema 反查。
            let udt_schema: String = row.try_get(3).trace_for("tokio_postgres::Row::try_get")?;
            let nullable: String = row.try_get(4).trace_for("tokio_postgres::Row::try_get")?;
            let default: Option<String> =
                row.try_get(5).trace_for("tokio_postgres::Row::try_get")?;
            let identity: String = row.try_get(6).trace_for("tokio_postgres::Row::try_get")?;
            let primary_key: bool = row.try_get(7).trace_for("tokio_postgres::Row::try_get")?;
            let enum_variants = self
                .db_first_postgres_enum_variants(&udt_schema, &udt_name)
                .await?;
            let auto_increment = identity == "YES"
                || default
                    .as_deref()
                    .is_some_and(|value| value.to_ascii_lowercase().contains("nextval("));
            columns.push(DbFirstColumn {
                name,
                type_name,
                nullable: nullable == "YES" && !primary_key,
                primary_key,
                auto_increment,
                enum_variants,
                default,
            });
        }
        Ok(columns)
    }

    async fn db_first_postgres_enum_variants(
        &self,
        schema_name: &str,
        type_name: &str,
    ) -> crate::Result<Vec<String>> {
        let rows = self
            .client
            .query(
                "SELECT e.enumlabel
                 FROM pg_type t
                 JOIN pg_enum e ON e.enumtypid = t.oid
                 JOIN pg_namespace n ON n.oid = t.typnamespace
                 WHERE n.nspname = $1 AND t.typname = $2
                 ORDER BY e.enumsortorder",
                &[&schema_name, &type_name],
            )
            .trace()
            .await?;
        rows.into_iter()
            .map(|row| row.try_get(0).trace_for("tokio_postgres::Row::try_get"))
            .collect()
    }

    async fn db_first_indexes(
        &self,
        schema_name: &str,
        table_name: &str,
    ) -> crate::Result<Vec<DbFirstIndex>> {
        let rows = self
            .client
            .query(
                // indkey 含 INCLUDE（存储覆盖）列而 indoption 只覆盖键列
                // （indnkeyatts），不按键列截断时 INCLUDE 列下标越界得到 NULL，
                // descending 的位运算结果为 NULL，try_get::<bool> 直接报错。
                "SELECT i.relname, ix.indisunique, a.attname, \
                        (COALESCE(ix.indoption[ord.ordinality - 1], 0) & 1) = 1 AS descending
                 FROM pg_index ix
                 JOIN pg_class i ON i.oid = ix.indexrelid
                 JOIN pg_class t ON t.oid = ix.indrelid
                 JOIN pg_namespace ns ON ns.oid = t.relnamespace
                 JOIN unnest(ix.indkey) WITH ORDINALITY AS ord(attnum, ordinality) ON TRUE
                 JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = ord.attnum
                 WHERE ns.nspname = $1 AND t.relname = $2 AND NOT ix.indisprimary
                   AND ord.ordinality <= ix.indnkeyatts
                 ORDER BY i.relname, ord.ordinality",
                &[&schema_name, &table_name],
            )
            .trace()
            .await?;
        let mut indexes = std::collections::BTreeMap::<String, DbFirstIndex>::new();
        for row in rows {
            let name: String = row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;
            let unique: bool = row.try_get(1).trace_for("tokio_postgres::Row::try_get")?;
            let column: String = row.try_get(2).trace_for("tokio_postgres::Row::try_get")?;
            let descending: bool = row.try_get(3).trace_for("tokio_postgres::Row::try_get")?;
            indexes
                .entry(name.clone())
                .or_insert_with(|| DbFirstIndex {
                    name,
                    columns: Vec::new(),
                    unique,
                })
                .columns
                .push(DbFirstIndexColumn {
                    name: column,
                    descending,
                });
        }
        Ok(indexes.into_values().collect())
    }

    async fn db_first_foreign_keys(
        &self,
        schema_name: &str,
        table_name: &str,
    ) -> crate::Result<Vec<DbFirstForeignKey>> {
        let rows = self
            .client
            .query(
                "SELECT con.conname, local_col.attname, ref_ns.nspname, ref_table.relname, \
                        ref_col.attname, con.confdeltype::text, con.confupdtype::text
                 FROM pg_constraint con
                 JOIN pg_class local_table ON local_table.oid = con.conrelid
                 JOIN pg_namespace local_ns ON local_ns.oid = local_table.relnamespace
                 JOIN pg_class ref_table ON ref_table.oid = con.confrelid
                 JOIN pg_namespace ref_ns ON ref_ns.oid = ref_table.relnamespace
                 JOIN unnest(con.conkey) WITH ORDINALITY AS local_key(attnum, ordinality) ON TRUE
                 JOIN unnest(con.confkey) WITH ORDINALITY AS ref_key(attnum, ordinality)
                   ON ref_key.ordinality = local_key.ordinality
                 JOIN pg_attribute local_col
                   ON local_col.attrelid = local_table.oid AND local_col.attnum = local_key.attnum
                 JOIN pg_attribute ref_col
                   ON ref_col.attrelid = ref_table.oid AND ref_col.attnum = ref_key.attnum
                 WHERE con.contype = 'f' AND local_ns.nspname = $1 AND local_table.relname = $2
                 ORDER BY con.conname, local_key.ordinality",
                &[&schema_name, &table_name],
            )
            .trace()
            .await?;
        let mut foreign_keys = Vec::with_capacity(rows.len());
        for row in rows {
            let name: String = row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;
            let column: String = row.try_get(1).trace_for("tokio_postgres::Row::try_get")?;
            let ref_schema: String = row.try_get(2).trace_for("tokio_postgres::Row::try_get")?;
            let ref_table: String = row.try_get(3).trace_for("tokio_postgres::Row::try_get")?;
            let ref_column: String = row.try_get(4).trace_for("tokio_postgres::Row::try_get")?;
            let on_delete: String = row.try_get(5).trace_for("tokio_postgres::Row::try_get")?;
            let on_update: String = row.try_get(6).trace_for("tokio_postgres::Row::try_get")?;
            foreign_keys.push(DbFirstForeignKey {
                name: Some(name),
                column,
                ref_schema: Some(ref_schema),
                ref_table,
                ref_column,
                on_delete: postgres_fk_action(&on_delete).map(str::to_string),
                on_update: postgres_fk_action(&on_update).map(str::to_string),
            });
        }
        Ok(foreign_keys)
    }

    // ===== 表迁移统一入口（table_migrate.rs）的内部自省与运维能力 =====
    //
    // 以下方法全部 pub(crate)：内省数据（索引定义/约束定义/触发器定义）
    // 不出 ormer，不设公开细粒度内省 API（规格书 §4.1 设计原则 ②）。

    /// 增强索引自省：在名称/列/唯一性之外补充定义文本（pg_get_indexdef）、
    /// 索引方法（pg_am）与 indisvalid，供索引语义 diff 消费：
    /// - 定义文本让特殊索引（method/expression/谓词）纳入比对；
    /// - indisvalid=false 的 CONCURRENTLY 失败残留被识别并清除。
    pub(crate) async fn index_facts(
        &self,
        schema_name: &str,
        table_name: &str,
    ) -> crate::Result<Vec<crate::table_migrate::ActualIndexFacts>> {
        let rows = self
            .client
            .query(
                "SELECT i.relname, ix.indisunique, ix.indisvalid, am.amname, \
                        pg_get_indexdef(i.oid) \
                 FROM pg_index ix \
                 JOIN pg_class i ON i.oid = ix.indexrelid \
                 JOIN pg_class t ON t.oid = ix.indrelid \
                 JOIN pg_namespace ns ON ns.oid = t.relnamespace \
                 JOIN pg_am am ON am.oid = i.relam \
                 WHERE ns.nspname = $1 AND t.relname = $2 AND NOT ix.indisprimary \
                 ORDER BY i.relname",
                &[&schema_name, &table_name],
            )
            .trace()
            .await?;
        let mut facts = Vec::with_capacity(rows.len());
        for row in rows {
            let name: String = row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;
            let unique: bool = row.try_get(1).trace_for("tokio_postgres::Row::try_get")?;
            let valid: bool = row.try_get(2).trace_for("tokio_postgres::Row::try_get")?;
            let method: String = row.try_get(3).trace_for("tokio_postgres::Row::try_get")?;
            let definition: String = row.try_get(4).trace_for("tokio_postgres::Row::try_get")?;
            let parsed = crate::table_migrate::parse_pg_index_definition(&definition);
            let columns = parsed
                .as_ref()
                .map(|parsed| {
                    crate::table_migrate::parse_plain_index_column_list(&parsed.columns)
                })
                .unwrap_or_default();
            let predicate = parsed.and_then(|parsed| parsed.predicate);
            facts.push(crate::table_migrate::ActualIndexFacts {
                name,
                columns,
                unique,
                valid,
                method: Some(method),
                definition: Some(definition),
                predicate,
            });
        }
        Ok(facts)
    }

    /// 表上存量 CHECK 约束（conname + pg_get_constraintdef），供 CHECK
    /// 约束闭环比对。
    pub(crate) async fn check_constraint_facts(
        &self,
        schema_name: &str,
        table_name: &str,
    ) -> crate::Result<Vec<crate::table_migrate::ActualCheckFacts>> {
        let rows = self
            .client
            .query(
                "SELECT con.conname, pg_get_constraintdef(con.oid) \
                 FROM pg_constraint con \
                 JOIN pg_class t ON t.oid = con.conrelid \
                 JOIN pg_namespace ns ON ns.oid = t.relnamespace \
                 WHERE con.contype = 'c' AND ns.nspname = $1 AND t.relname = $2 \
                 ORDER BY con.conname",
                &[&schema_name, &table_name],
            )
            .trace()
            .await?;
        rows.into_iter()
            .map(|row| {
                let name: String = row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;
                let definition: String =
                    row.try_get(1).trace_for("tokio_postgres::Row::try_get")?;
                Ok(crate::table_migrate::ActualCheckFacts { name, definition })
            })
            .collect()
    }

    /// 现有主键约束名（ChangePrimaryKey 的 DROP 子动作需要）。
    pub(crate) async fn primary_key_constraint_name(
        &self,
        schema_name: &str,
        table_name: &str,
    ) -> crate::Result<Option<String>> {
        let row = self
            .client
            .query_opt(
                "SELECT con.conname \
                 FROM pg_constraint con \
                 JOIN pg_class t ON t.oid = con.conrelid \
                 JOIN pg_namespace ns ON ns.oid = t.relnamespace \
                 WHERE con.contype = 'p' AND ns.nspname = $1 AND t.relname = $2 \
                 LIMIT 1",
                &[&schema_name, &table_name],
            )
            .trace()
            .await?;
        row.map(|row| row.try_get(0).trace_for("tokio_postgres::Row::try_get")).transpose()
    }

    /// 表上所有 INVALID（indisvalid=false）残留索引名（CONCURRENTLY 失败
    /// 产物，不含主键索引），供 apply 执行前/重试前自愈清理。
    pub(crate) async fn invalid_index_names(
        &self,
        schema_name: &str,
        table_name: &str,
    ) -> crate::Result<Vec<String>> {
        let rows = self
            .client
            .query(
                "SELECT i.relname \
                 FROM pg_index ix \
                 JOIN pg_class i ON i.oid = ix.indexrelid \
                 JOIN pg_class t ON t.oid = ix.indrelid \
                 JOIN pg_namespace ns ON ns.oid = t.relnamespace \
                 WHERE ns.nspname = $1 AND t.relname = $2 \
                   AND NOT ix.indisvalid AND NOT ix.indisprimary",
                &[&schema_name, &table_name],
            )
            .trace()
            .await?;
        rows.into_iter()
            .map(|row| row.try_get(0).trace_for("tokio_postgres::Row::try_get"))
            .collect()
    }

    /// 表是否为 TimescaleDB hypertable（_timescaledb_catalog.hypertable 登记）。
    /// hypertable 不支持 CREATE INDEX CONCURRENTLY（0A000），索引迁移需退回
    /// 普通建索引（事务化执行、失败即回滚，无 INVALID 残留）。扩展未安装时
    /// 直接返回 false，不触碰不存在的目录表。
    pub(crate) async fn is_hypertable_table(
        &self,
        schema_name: &str,
        table_name: &str,
    ) -> crate::Result<bool> {
        let installed = if let Some(&installed) = self.timescaledb.get() {
            installed
        } else {
            let installed: bool = self
                .client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'timescaledb')",
                    &[],
                )
                .trace()
                .await?
                .try_get(0)
                .trace_for("tokio_postgres::Row::try_get")?;
            let _ = self.timescaledb.set(installed);
            installed
        };
        if !installed {
            return Ok(false);
        }
        let row = self
            .client
            .query_opt(
                "SELECT true FROM _timescaledb_catalog.hypertable \
                 WHERE schema_name = $1 AND table_name = $2",
                &[&schema_name, &table_name],
            )
            .trace()
            .await?;
        Ok(row.is_some())
    }

    /// 幂等安装扩展（CREATE EXTENSION IF NOT EXISTS）。名称由统一层校验为
    /// 纯标识符后拼接（该语句不支持参数绑定）。
    pub(crate) async fn ensure_extension(&self, name: &str) -> crate::Result<()> {
        let quoted = crate::model::quote_identifier(self.db_type, name);
        traced_pg_execute_empty(
            &self.client,
            &format!("CREATE EXTENSION IF NOT EXISTS {quoted}"),
        )
        .await?;
        Ok(())
    }

    /// 查询库是否存在（pg_database + 绑定参数，无注入面）。
    pub(crate) async fn database_exists(&self, name: &str) -> crate::Result<bool> {
        let row = self
            .client
            .query_opt(
                "SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname = $1)",
                &[&name],
            )
            .trace()
            .await?;
        Ok(row.map(|row| row.get(0)).unwrap_or(false))
    }

    /// 建库（只要不存在即新建；结束时目标库存在即成功，已存在时同样返回
    /// Ok(())）。SQL 由 [`create_database_sql`] 校验并生成后在自身连接上执行
    /// （CREATE DATABASE 不能进事务块）。
    pub(crate) async fn create_database(&self, name: &str) -> crate::Result<()> {
        if self.database_exists(name).await? {
            return Ok(());
        }
        let sql = create_database_sql(name)?;
        traced_pg_execute_empty(&self.client, &sql).await?;
        if !self.database_exists(name).await? {
            return Err(crate::ormer_error!(
                "create_database {name:?} reported success but the database is missing"
            ));
        }
        Ok(())
    }

    /// 删库（恒 WITH (FORCE)，先终止该库全部连接；库不存在视为已删，幂等）。
    pub(crate) async fn drop_database(&self, name: &str) -> crate::Result<()> {
        let sql = drop_database_sql(name)?;
        // WITH (FORCE) 已 terminate 该库全部会话，但 TimescaleDB 后台 worker
        // （Scheduler / Telemetry Reporter 等）的退出可能滞后于 FORCE 的
        // 等待窗口（实测可到 ~20s），55006 时退避重试直到窗口耗尽。
        let deadline = tokio::time::Instant::now()
            + tokio::time::Duration::from_secs(Self::DROP_DATABASE_55006_RETRY_WINDOW_SECS);
        loop {
            match traced_pg_execute_empty(&self.client, &sql).await {
                Ok(_) => return Ok(()),
                Err(err) => {
                    let code_matches = matches!(
                        &err,
                        crate::OrmerError::Database { code: Some(code), .. } if code == "55006"
                    );
                    if code_matches && tokio::time::Instant::now() < deadline {
                        tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
                        continue;
                    }
                    return Err(err);
                }
            }
        }
    }

    /// 在指定库上幂等应用扩展（CREATE EXTENSION IF NOT EXISTS ... CASCADE）。
    /// PG 的 CREATE EXTENSION 只作用于连接所在库：克隆自身连接配置、改写
    /// 目标库后另开一条连接执行、用完即关（连接对象 drop 时关闭）。目标库
    /// 不存在按连接失败报错。池化连接（`from_pool`）取不到连接配置，返回错误。
    pub(crate) async fn apply_extension(&self, database: &str, name: &str) -> crate::Result<()> {
        let mut config = self.connect_config.clone().ok_or_else(|| {
            crate::ormer_error!(
                "apply_extension is unavailable on pooled connections \
                 (bb8-postgres does not expose its connection config); \
                 connect via Database::connect instead"
            )
        })?;
        config.dbname(database);
        let (client, connection) = config.connect(NoTls).trace().await?;
        let driver = tokio::spawn(async move {
            if let Err(err) = connection.await {
                eprintln!("[ormer] {err}");
            }
        });
        let sql = create_extension_sql(name)?;
        let result = traced_pg_execute_empty(&client, &sql).await.map(|_| ());
        // 显式关闭并等 driver 退出：client drop 只触发关闭，PG 侧 backend
        // 的终结要等连接任务结束。不等就返回的话，紧随其后的
        // drop_database 会撞 55006（库仍被本扩展连接占用）。
        drop(client);
        let _ = driver.await;
        result
    }

    /// 连接层探活：SELECT 1（QuestDB 复用本后端连接，同样支持）。
    pub(crate) async fn ping(&self) -> crate::Result<()> {
        traced_pg_execute_empty(&self.client, "SELECT 1").await?;
        Ok(())
    }

    /// 从 bb8 连接池租借一条连接创建 Database
    ///
    /// 租借的连接由 `Database` 直接持有（`Deref` 暴露 `&Client` 视图），
    /// `Database` drop 时随 bb8 `PooledConnection` 的 Drop 自动归还池并唤醒等待者；
    /// `begin` 的事务专用连接也从同一 `pool` 中另取。
    pub async fn from_pool(db_type: DbType, pool: PgPool) -> crate::Result<Self> {
        let pooled = FutureTraceExt::trace(pool.get_owned()).await?;
        Ok(Self {
            client: PgClientHandle::Pooled(pooled),
            pool: Some(pool),
            db_type,
            // bb8-postgres 0.9 的 PostgresConnectionManager 不暴露连接配置
            //（config 字段私有、无 getter），池化模式无法重构到其他库的连接；
            // `apply_extension` 在此模式下返回明确错误。
            connect_config: None,
            timescaledb: std::sync::OnceLock::new(),
            routed_tables: tokio::sync::RwLock::new(std::collections::HashSet::new()),
        })
    }

    /// 创建表 - 返回执行器
    pub fn create_table<T: WritableModel>(&self) -> CreateTableExecutor<'_, T> {
        CreateTableExecutor {
            client: &self.client,
            db_type: self.db_type,
            table_name: None,
            route_columnstore: false,
            _marker: std::marker::PhantomData,
        }
    }

    /// 插入记录 - 返回执行器
    ///
    /// `execute()` 的自增 id 仅在单行插入时有明确语义；批量插入的返回 id
    /// （本后端取 RETURNING 首行）不做保证。
    pub fn insert<I: crate::model::Insertable>(&self, models: I) -> InsertExecutor<'_, I> {
        InsertExecutor {
            db: self,
            models,
            conflict: None,
            _marker: std::marker::PhantomData,
        }
    }

    pub fn insert_partial<T: WritableModel>(&self) -> InsertPartialExecutor<'_, T> {
        InsertPartialExecutor {
            db: self,
            assignments: Vec::new(),
            source_table: None,
            table_route: crate::model::TableRoute::new(),
            _marker: PhantomData,
        }
    }

    pub fn insert_model<T>(
        &self,
        model: impl crate::model::InsertModel<T>,
    ) -> InsertPartialExecutor<'_, T>
    where
        T: WritableModel,
    {
        self.insert_partial::<T>()
            .with_source_table(model.insert_table_name())
            .with_assignments(model.insert_assignments())
    }

    /// 插入或更新记录 - 返回执行器
    pub fn insert_or_update<I: crate::model::Insertable>(
        &self,
        models: I,
    ) -> InsertOrUpdateExecutor<'_, I> {
        InsertOrUpdateExecutor {
            db: self,
            models,
            _marker: std::marker::PhantomData,
        }
    }

    /// 插入或忽略记录 - 返回执行器（存在重复主键时忽略）
    pub fn insert_or_ignore<I: crate::model::Insertable>(
        &self,
        models: I,
    ) -> InsertOrIgnoreExecutor<'_, I> {
        InsertOrIgnoreExecutor {
            db: self,
            models,
            _marker: std::marker::PhantomData,
        }
    }



    pub(crate) async fn check_table_is_hypertable<T: Model>(&self) -> crate::Result<bool> {
        let sql = "SELECT to_regclass('timescaledb_information.hypertables') IS NOT NULL";
        let row = self.client.query_one(sql, &[]).trace().await?;
        let has_hypertables_view: bool =
            row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;

        if !has_hypertables_view {
            return Ok(false);
        }

        let (schema_name, table_name) = split_schema_table_name(T::TABLE_NAME, "public");
        let sql = r#"
            SELECT COUNT(*)
            FROM timescaledb_information.hypertables
            WHERE hypertable_schema = $1 AND hypertable_name = $2
        "#;
        let row = self
            .client
            .query_one(sql, &[&schema_name, &table_name])
            .trace()
            .await?;
        let count: i64 = row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;

        Ok(count > 0)
    }

    async fn check_hypertable_dimensions<T: Model>(
        &self,
        time_column: &str,
        chunk_interval: std::time::Duration,
    ) -> crate::Result<(i64, i64, i64)> {
        let sql = "SELECT to_regclass('timescaledb_information.dimensions') IS NOT NULL";
        let row = self.client.query_one(sql, &[]).trace().await?;
        let has_dimensions_view: bool = row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;

        if !has_dimensions_view {
            return Err(crate::ormer_error!(
                "Schema mismatch: table {}, reason: TimescaleDB dimensions metadata is unavailable",
                T::TABLE_NAME
            ));
        }

        let (schema_name, table_name) = split_schema_table_name(T::TABLE_NAME, "public");
        let expected_interval = to_postgres_interval(chunk_interval);
        let expected_spaces = T::hypertable_space_infos();
        // 拉取全部维度行：时间维度由 SQL 参数化比对 interval，空间维度在
        // Rust 侧逐列匹配，支持多个空间分区维度。
        let sql = r#"
            SELECT column_name, dimension_type, num_partitions,
                   (column_name = $3 AND time_interval = $4::interval) AS matches_time
            FROM timescaledb_information.dimensions
            WHERE hypertable_schema = $1 AND hypertable_name = $2
        "#;
        let rows = self
            .client
            .query(sql, &[&schema_name, &table_name, &time_column, &expected_interval])
            .trace()
            .await?;
        let dimension_count = rows.len() as i64;
        let time_dimension_count = rows
            .iter()
            .filter(|row| {
                row.try_get::<_, bool>(3)
                    .trace_for("tokio_postgres::Row::try_get")
                    .unwrap_or(false)
            })
            .count() as i64;
        let space_dimension_count = expected_spaces
            .iter()
            .filter(|(space_column, partitions)| {
                rows.iter().any(|row| {
                    let column_name: String = row.try_get(0).unwrap_or_default();
                    let dimension_type: String = row.try_get(1).unwrap_or_default();
                    let num_partitions: Option<i16> = row.try_get(2).ok().flatten();
                    column_name == *space_column
                        && dimension_type == "Space"
                        && num_partitions == Some(*partitions as i16)
                })
            })
            .count() as i64;
        Ok((dimension_count, time_dimension_count, space_dimension_count))
    }

    async fn validate_table_hypertable<T: Model>(&self) -> crate::Result<()> {
        let expected_hypertable = T::hypertable_info();
        let actual_hypertable = self.check_table_is_hypertable::<T>().trace().await?;

        if expected_hypertable.is_some() != actual_hypertable {
            return Err(crate::ormer_error!(
                "Schema mismatch: table {}, reason: Hypertable mismatch: expected {}, but actual is {}",
                T::TABLE_NAME,
                if expected_hypertable.is_some() {
                    "hypertable"
                } else {
                    "regular table"
                },
                if actual_hypertable {
                    "hypertable"
                } else {
                    "regular table"
                }
            ));
        }

        if let Some((time_column, chunk_interval)) = expected_hypertable {
            let (dimension_count, time_dimension_count, space_dimension_count) = self
                .check_hypertable_dimensions::<T>(time_column, chunk_interval)
                .await?;
            let expected_spaces = T::hypertable_space_infos();
            let expected_dimension_count = 1 + expected_spaces.len() as i64;
            let expected_space_text = expected_spaces
                .iter()
                .map(|(column, partitions)| {
                    format!(
                        ", one space dimension on column '{}' with {} partitions",
                        column, partitions
                    )
                })
                .collect::<String>();

            if dimension_count != expected_dimension_count
                || time_dimension_count != 1
                || space_dimension_count != expected_spaces.len() as i64
            {
                return Err(crate::ormer_error!(
                    "Schema mismatch: table {}, reason: Hypertable dimension mismatch: expected {} dimensions (one time dimension on column '{}' with chunk interval '{}'{}), but actual dimensions={} matching_time_dimensions={} matching_space_dimensions={}",
                    T::TABLE_NAME,
                    expected_dimension_count,
                    time_column,
                    chunk_interval.to_interval_string(),
                    expected_space_text,
                    dimension_count,
                    time_dimension_count,
                    space_dimension_count
                ));
            }
        }

        Ok(())
    }

    pub(crate) async fn validate_hypertable_for_migration<T: Model>(&self) -> crate::Result<()> {
        self.validate_table_hypertable::<T>().await
    }




    /// 批量插入或更新记录（遇到重复键时更新）
    pub async fn insert_or_update_batch<T: Model>(&self, models: &[&T]) -> crate::Result<()> {
        if models.is_empty() {
            return Ok(());
        }

        // 构建批量插入或更新的 SQL: INSERT INTO table (cols) VALUES (...), (...) ON CONFLICT (primary_keys) DO UPDATE SET ...
        // 与事务版一致：自增主键已设置的行携带主键冲突更新，未设置的行由序列生成；
        // TimescaleDB/PG 拆表模型写入路由子表
        let routed = common_helpers::routed_insert_table_name::<T>(DbType::PostgreSQL, models)?;
        self.ensure_routed_table::<T>(&routed).await?;
        let statements = common_helpers::build_auto_increment_aware_upsert_statements::<T>(
            DbType::PostgreSQL,
            "INSERT INTO",
            &routed,
            models,
            |sql, columns| common_helpers::append_standard_upsert_clause::<T>(DbType::PostgreSQL, sql, columns),
        )?;
        for statement in statements {
            let rust_types =
                pg_upsert_param_rust_types::<T>(statement.row_count, &statement.columns);
            pg_execute_with_types(&self.client, &statement.sql, &statement.params, &rust_types)
                .await?;
        }
        Ok(())
    }

    /// 批量插入或忽略记录（遇到重复键时忽略；按绑定参数上限分块）
    pub async fn insert_or_ignore_batch<T: Model>(&self, models: &[&T]) -> crate::Result<()> {
        if models.is_empty() {
            return Ok(());
        }

        // INSERT INTO table (cols) VALUES (...), (...) ON CONFLICT (primary_key) DO NOTHING
        // 与执行器 to_sql 共用同一语句构建入口（分块 + 每块参数类型）；
        // TimescaleDB/PG 拆表模型写入路由子表
        let routed = common_helpers::routed_insert_table_name::<T>(DbType::PostgreSQL, models)?;
        self.ensure_routed_table::<T>(&routed).await?;
        let statements = build_pg_insert_or_ignore_statements::<T>(&routed, models)?;
        for statement in statements {
            let rust_types = pg_upsert_param_rust_types::<T>(statement.row_count, &T::insert_columns());
            pg_execute_with_types(&self.client, &statement.sql, &statement.params, &rust_types)
                .await?;
        }
        Ok(())
    }

    /// 创建 Select 查询执行器
    pub fn select<T: Model>(&self) -> SelectExecutor<'_, T> {
        SelectExecutor {
            select: Select::<T>::new(),
            client: &self.client,
            _marker: PhantomData,
        }
    }

    /// 创建分组聚合查询执行器
    pub fn select_column<T: Model, V>(&self) -> ProjectionSelectExecutor<'_, T, V> {
        ProjectionSelectExecutor {
            select: ProjectionSelect::<T, V>::new(),
            client: &self.client,
            _marker: PhantomData,
        }
    }

    /// 创建 Delete 执行器
    pub fn delete<T: WritableModel>(&self) -> DeleteExecutor<'_, T> {
        DeleteExecutor {
            filters: Vec::new(),
            versioned: false,
            table_route: crate::model::TableRoute::new(),
            db_type: self.db_type,
            client: &self.client,
            _marker: PhantomData,
        }
    }

    /// 创建按块删除执行器。
    ///
    /// QuestDB 生成 `ALTER TABLE ... DROP PARTITION`；PostgreSQL 优先
    /// TimescaleDB `drop_chunks`（首次执行时探测扩展并随连接缓存，未安装时
    /// 回退为对齐边界的行删除，SQL trace 中带 `block_delete_fallback` 标注）。
    pub fn delete_blocks<T: Model>(&self) -> BlockDeleteExecutor<'_, T> {
        BlockDeleteExecutor {
            db_type: self.db_type,
            key: common_helpers::resolve_block_key::<T>(self.db_type).ok(),
            range: None,
            table_route: crate::model::TableRoute::new(),
            client: &self.client,
            timescaledb: &self.timescaledb,
            _marker: PhantomData,
        }
    }

    /// 创建 Update 执行器
    pub fn update<T: WritableModel>(&self) -> UpdateExecutor<'_, T> {
        UpdateExecutor {
            sets: Vec::new(),
            filters: Vec::new(),
            model_updates: Vec::new(),
            table_route: crate::model::TableRoute::new(),
            client: &self.client,
            db_type: self.db_type,
            _marker: PhantomData,
        }
    }

    /// 创建 Related 查询执行器（关联查询）
    pub fn related<T: Model + 'static, R: Model>(&self) -> RelatedSelectExecutor<'_, T, R> {
        RelatedSelectExecutor {
            select: Select::<T>::new().from::<R>(),
            client: &self.client,
            _marker: PhantomData,
        }
    }

    /// 开始事务
    ///
    /// 事务使用专用连接：池化模式下从 bb8 池另取一条独占连接（commit/rollback/
    /// drop 兜底回滚后归还），事务期间同一池上的其他操作不会混入事务；
    /// 直连模式下连接本就为该 `Database` 独占，直接复用。
    pub async fn begin(&self) -> crate::Result<Transaction<'_>> {
        // 能力矩阵：QuestDB 连接 transactions=false（统一层 Database::begin
        // 已先行拦截，此处为直接使用后端 API 的防线）。
        crate::Capabilities::ensure(self.db_type, |caps| caps.transactions, "transactions")?;
        let conn = match &self.pool {
            Some(pool) => {
                let pooled = FutureTraceExt::trace(pool.get_owned()).await?;
                traced_pg_execute_empty(&pooled, "BEGIN").await?;
                PgClientHandle::Pooled(pooled)
            }
            None => {
                let PgClientHandle::Owned(client) = &self.client else {
                    unreachable!("pooled database always carries the bb8 pool");
                };
                traced_pg_execute_empty(client, "BEGIN").await?;
                PgClientHandle::Owned(std::sync::Arc::clone(client))
            }
        };
        Ok(Transaction {
            conn: Some(conn),
            state: common_helpers::TransactionState::Active,
            _marker: std::marker::PhantomData,
        })
    }

    /// 删除表 - 返回执行器
    pub fn drop_table<T: WritableModel>(&self) -> DropTableExecutor<'_, T> {
        DropTableExecutor {
            client: &self.client,
            db_type: self.db_type,
            table_route: crate::model::TableRoute::new(),
            _marker: std::marker::PhantomData,
        }
    }

    /// 清空表数据 - 返回执行器（`TRUNCATE TABLE`，QuestDB 唯一的清空手段）
    pub fn truncate_table<T: WritableModel>(&self) -> TruncateTableExecutor<'_, T> {
        TruncateTableExecutor {
            client: &self.client,
            db_type: self.db_type,
            table_route: crate::model::TableRoute::new(),
            _marker: std::marker::PhantomData,
        }
    }

    /// 执行原生非查询 SQL 并返回影响的行数
    pub async fn execute_sql(&self, sql: impl IntoRawSql) -> crate::Result<u64> {
        let sql = sql.into_raw_sql();
        let (sql, params) = sql.render(DbType::PostgreSQL)?;
        self.exec_raw(&sql, params).await
    }

    pub(crate) async fn select_raw<V, C>(&self, sql: &str, params: Vec<Value>) -> crate::Result<C>
    where
        V: crate::model::FromRowValues,
        C: FromIterator<V>,
    {
        let sql = questdb_nonce_sql(self.db_type, sql);
        let rows = pg_query_untyped(&self.client, sql.as_ref(), &params).await?;
        let mut results = Vec::new();
        for row in rows {
            results.push(pg_decode_row_values_from_row(&row, row.columns().len())?);
        }
        Ok(results.into_iter().collect())
    }

    pub(crate) async fn select_raw_with_types<V, C>(
        &self,
        sql: &str,
        params: Vec<Value>,
        rust_types: Vec<&'static str>,
    ) -> crate::Result<C>
    where
        V: crate::model::FromRowValues,
        C: FromIterator<V>,
    {
        let sql = questdb_nonce_sql(self.db_type, sql);
        let rows = pg_query_for_query(&self.client, sql.as_ref(), &params, &rust_types).await?;
        let mut results = Vec::new();
        for row in rows {
            results.push(pg_decode_row_values_from_row(&row, row.columns().len())?);
        }
        Ok(results.into_iter().collect())
    }

    pub(crate) async fn exec_raw(&self, sql: &str, params: Vec<Value>) -> crate::Result<u64> {
        let sql = questdb_nonce_sql(self.db_type, sql);
        pg_execute_untyped(&self.client, sql.as_ref(), &params).await
    }

    pub(crate) async fn migration_history(&self) -> crate::Result<Vec<(u64, String, u64)>> {
        let base_sql = if self.db_type.is_questdb() {
            // QuestDB 回滚后保留行，需过滤 rolled_back；查询语句统一经
            // questdb_nonce_sql 绕过 DDL 后不失效的语句缓存
            "SELECT version, name, checksum FROM __ormer_migrations \
             WHERE rolled_back = FALSE ORDER BY version"
        } else {
            "SELECT version, name, checksum FROM __ormer_migrations ORDER BY version"
        };
        let sql = questdb_nonce_sql(self.db_type, base_sql);
        let rows = self.client.query(sql.as_ref(), &[]).trace().await?;
        rows.into_iter()
            .map(|row| {
                let version: i64 = row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;
                let name: String = row.try_get(1).trace_for("tokio_postgres::Row::try_get")?;
                let checksum = row
                    .try_get::<_, String>(2)
                    .trace_for("tokio_postgres::Row::try_get")?
                    .parse::<u64>()
                    .map_err(|_| {
                        crate::ormer_error!("Migration checksum is not a valid unsigned integer")
                    })?;
                Ok((
                    u64::try_from(version)
                        .map_err(|_| crate::ormer_error!("Migration version cannot be negative"))?,
                    name,
                    checksum,
                ))
            })
            .collect()
    }

    /// QuestDB 表结构自省：查询元函数 `table_columns('表名')`。
    ///
    /// QuestDB 不支持 information_schema，改用原生元函数；列全部可空，
    /// designated timestamp 列映射为 primary_key 标记供迁移逻辑参考。
    /// 返回 `None` 表示表不存在。
    #[cfg(feature = "questdb")]
    pub(crate) async fn questdb_schema_columns(
        &self,
        table_name: &str,
    ) -> crate::Result<Option<Vec<SchemaColumn>>> {
        let table = crate::model::table_name_without_schema(table_name);
        let base_sql = format!(
            "SELECT column, type, designated, indexed FROM table_columns('{}')",
            table.replace('\'', "''")
        );
        // DDL 敏感查询：经 questdb_nonce_sql 绕过 DDL 后不失效的语句缓存
        let sql = questdb_nonce_sql(self.db_type, &base_sql);
        let rows = self.client.query(sql.as_ref(), &[]).trace().await?;
        if rows.is_empty() {
            return Ok(None);
        }
        let mut columns = Vec::with_capacity(rows.len());
        for row in rows {
            let name: String = row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;
            let type_name: String = row.try_get(1).trace_for("tokio_postgres::Row::try_get")?;
            let designated: bool = row.try_get(2).trace_for("tokio_postgres::Row::try_get")?;
            let _indexed: bool = row.try_get(3).trace_for("tokio_postgres::Row::try_get")?;
            columns.push(crate::migration::schema_column(name, type_name, true, designated));
        }
        Ok(Some(columns))
    }

    pub(crate) async fn schema_columns(
        &self,
        table_name: &str,
    ) -> crate::Result<Option<Vec<SchemaColumn>>> {
        let (schema_name, table_name) = split_schema_table_name(table_name, "public");
        let exists = self
            .client
            .query_one(
                "SELECT EXISTS (
                    SELECT 1 FROM information_schema.tables
                    WHERE table_schema = $1 AND table_name = $2
                )",
                &[&schema_name, &table_name],
            )
            .trace()
            .await?
            .try_get::<_, bool>(0)
            .trace_for("tokio_postgres::Row::try_get")?;
        if !exists {
            return Ok(None);
        }
        let rows = self
            .client
            .query(
                "SELECT c.column_name, c.data_type, c.udt_name, c.is_nullable, \
                        EXISTS (
                            SELECT 1
                            FROM information_schema.table_constraints tc
                            JOIN information_schema.key_column_usage kcu
                              ON tc.constraint_name = kcu.constraint_name
                             AND tc.table_schema = kcu.table_schema
                             AND tc.table_name = kcu.table_name
                            WHERE tc.constraint_type = 'PRIMARY KEY'
                              AND kcu.table_schema = c.table_schema
                              AND kcu.table_name = c.table_name
                              AND kcu.column_name = c.column_name
                        ) AS is_primary,
                        CASE a.attcompression
                            WHEN 'p' THEN 'pglz'
                            WHEN 'l' THEN 'lz4'
                            ELSE NULL
                        END AS compression
                 FROM information_schema.columns c
                 JOIN pg_namespace ns
                   ON ns.nspname = c.table_schema
                 JOIN pg_class rel
                   ON rel.relnamespace = ns.oid AND rel.relname = c.table_name
                 JOIN pg_attribute a
                   ON a.attrelid = rel.oid
                  AND a.attname = c.column_name
                  AND a.attnum > 0
                  AND NOT a.attisdropped
                 WHERE c.table_schema = $1 AND c.table_name = $2
                 ORDER BY c.ordinal_position",
                &[&schema_name, &table_name],
            )
            .trace()
            .await?;
        let mut columns = Vec::with_capacity(rows.len());
        for row in rows {
            let name: String = row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;
            let type_name: String = row.try_get(1).trace_for("tokio_postgres::Row::try_get")?;
            let udt_name: String = row.try_get(2).trace_for("tokio_postgres::Row::try_get")?;
            let nullable: String = row.try_get(3).trace_for("tokio_postgres::Row::try_get")?;
            let primary_key: bool = row.try_get(4).trace_for("tokio_postgres::Row::try_get")?;
            let compression: Option<String> =
                row.try_get(5).trace_for("tokio_postgres::Row::try_get")?;
            let type_name = if type_name == "USER-DEFINED" || type_name == "ARRAY" {
                udt_name
            } else {
                type_name
            };
            columns.push(schema_column_with_compression(
                name,
                type_name,
                nullable == "YES",
                primary_key,
                compression,
            ));
        }
        Ok(Some(columns))
    }

    /// 表行数（SELECT count(*)）。保数据重建路径的前置检查与回灌对账用。
    pub(crate) async fn table_row_count(
        &self,
        schema_name: &str,
        table_name: &str,
    ) -> crate::Result<i64> {
        let qualified =
            crate::model::quote_qualified_identifier(self.db_type, &format!("{schema_name}.{table_name}"));
        let row = self
            .client
            .query_one(&format!("SELECT count(*) FROM {qualified}"), &[])
            .trace()
            .await?;
        row.try_get::<_, i64>(0)
            .trace_for("tokio_postgres::Row::try_get")
    }

    /// 主键冲突预检执行器（保数据重建前置检查 b，拍板 2026-10-14：检出冲突
    /// 组即触发自动去重——保留每组最早写入一行，其余按 ON CONFLICT DO NOTHING
    /// 语义丢弃）：按给定分组表达式 GROUP BY，取 HAVING count(*) > 1 的
    /// 冲突组样例。每行返回各分组表达式的 `::text` 形值（NULL → None），
    /// 末列为组内行数文本，仅作存在性判定引用。
    pub(crate) async fn duplicate_key_samples(
        &self,
        schema_name: &str,
        table_name: &str,
        group_expressions: &[String],
        sample_limit: usize,
    ) -> crate::Result<Vec<Vec<Option<String>>>> {
        let qualified =
            crate::model::quote_qualified_identifier(self.db_type, &format!("{schema_name}.{table_name}"));
        let group_list = group_expressions.join(", ");
        let select_list = group_expressions
            .iter()
            .map(|expression| format!("{expression}::text"))
            .chain(std::iter::once("count(*)::text".to_string()))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT {select_list} FROM {qualified} \
             GROUP BY {group_list} HAVING count(*) > 1 LIMIT {sample_limit}"
        );
        let rows = self.client.query(&sql, &[]).trace().await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                (0..row.len())
                    .map(|index| row.try_get::<_, Option<String>>(index).ok().flatten())
                    .collect()
            })
            .collect())
    }

    /// 表达式（老表列引用）是否存在 NULL 行（LIMIT 1 探测，保数据重建
    /// 前置检查 b：新主键列含 NULL 时回灌 INSERT 会因 NOT NULL 失败）。
    pub(crate) async fn expression_has_null(
        &self,
        schema_name: &str,
        table_name: &str,
        expression: &str,
    ) -> crate::Result<bool> {
        let qualified =
            crate::model::quote_qualified_identifier(self.db_type, &format!("{schema_name}.{table_name}"));
        let sql = format!("SELECT 1 FROM {qualified} WHERE {expression} IS NULL LIMIT 1");
        Ok(self
            .client
            .query_opt(&sql, &[])
            .trace()
            .await?
            .is_some())
    }

    /// 检查连接是否有效
    pub async fn is_valid(&self) -> bool {
        traced_pg_execute_empty(&self.client, "SELECT 1")
            .await
            .is_ok()
    }
}

/// PostgreSQL 事务对象
///
/// 事务运行在专用连接上：池化模式下为从 bb8 池租借的独占连接，
/// commit/rollback/drop 兜底回滚后随句柄 Drop 归还池；直连模式下为
/// `Database` 独占连接的共享句柄。
pub struct Transaction<'a> {
    conn: Option<PgClientHandle>,
    state: common_helpers::TransactionState,
    _marker: std::marker::PhantomData<&'a ()>,
}

impl<'a> Drop for Transaction<'a> {
    fn drop(&mut self) {
        if !self.state.is_active() {
            return;
        }

        self.state = common_helpers::TransactionState::RolledBack;
        let Some(conn) = self.conn.take() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move {
                    // ROLLBACK 失败只记录：连接随后 Drop 归还 bb8 池，
                    // 若连接已损坏 bb8 会因 has_broken 废弃而不归池
                    if let Err(err) = traced_pg_execute_empty(&conn, "ROLLBACK").await {
                        eprintln!(
                            "[ormer] failed to roll back abandoned PostgreSQL transaction: {err}"
                        );
                    }
                    // conn 随任务结束 Drop：池化连接归还 bb8 池
                });
            }
            Err(_) => {
                // 不在 tokio 运行时上下文：tokio_postgres 的语句只是向连接驱动任务
                // 发消息并等待响应，不依赖当前线程的 reactor，可用同步 executor 驱动：
                // - 驱动任务仍在某运行时上运行：ROLLBACK 正常下发，连接干净归池；
                // - 运行时已关闭（驱动任务已取消）：立即返回错误，连接实际已随
                //   socket 关闭断开，服务端会回滚该事务，bb8 也因 has_broken 废弃该连接。
                // 绝不在 Drop 中 panic。
                if let Err(err) =
                    futures::executor::block_on(traced_pg_execute_empty(&conn, "ROLLBACK"))
                {
                    eprintln!(
                        "[ormer] failed to roll back abandoned PostgreSQL transaction on drop: {err}"
                    );
                }
            }
        }
    }
}

/// 事务中的插入执行器
pub struct TransactionInsertExecutor<'a, I: crate::model::Insertable> {
    client: &'a tokio_postgres::Client,
    models: I,
    conflict: Option<InsertConflict>,
    _marker: std::marker::PhantomData<I::Model>,
}

impl_insert_conflict_methods!(TransactionInsertExecutor);

impl<'a, I: crate::model::Insertable + Send + Sync> TransactionInsertExecutor<'a, I> {
    pub fn to_sql(&self) -> crate::Result<SqlStatement> {
        let refs = self.models.as_refs();
        if refs.is_empty() {
            return Ok(SqlStatement::batch(DbType::PostgreSQL, Vec::new()));
        }

        if common_helpers::auto_increment_column::<I::Model>().is_some() {
            return pg_auto_increment_returning_batch::<I::Model>(&refs, self.conflict.as_ref());
        }

        let statements = common_helpers::build_insert_statements_with_conflict::<I::Model>(
            DbType::PostgreSQL,
            &refs,
            self.conflict.as_ref(),
        )?;

        Ok(SqlStatement::batch(
            DbType::PostgreSQL,
            statements
                .into_iter()
                .map(|statement| {
                    let rust_types = pg_insert_param_rust_types::<I::Model>(
                        statement.row_count,
                        self.conflict.as_ref(),
                    );
                    SingleSqlStatement::new(statement.sql, statement.params)
                        .with_param_rust_types(rust_types)
                })
                .collect(),
        ))
    }

    /// 执行插入并返回自增主键。
    ///
    /// 自增主键回填约定（跨后端统一）：仅单行插入时返回的 id 有明确语义；
    /// 批量插入多条时取 RETURNING 首行 id，不应依赖批量插入返回的 id。
    pub async fn execute(mut self) -> crate::Result<<I::Model as Model>::AutoIncrementKeyType> {
        // 事务只在 transactions=true 的 PostgreSQL 连接上存在，此处仍统一经
        // 能力矩阵 copy 判定，与非事务路径保持同一门控入口。
        let use_copy = crate::Capabilities::of(DbType::PostgreSQL).copy && {
            let refs = self.models.as_refs();
            pg_should_use_copy_insert::<I::Model>(&refs, self.conflict.as_ref())
        };
        if use_copy {
            let hook_ctx = HookContext::new(HookOperation::Insert).transaction();
            self.models.run_before_insert(hook_ctx).await?;
            let refs = self.models.as_refs();
            let routed =
                common_helpers::routed_insert_table_name::<I::Model>(DbType::PostgreSQL, &refs)?;
            ensure_routed_table_on_client::<I::Model>(self.client, DbType::PostgreSQL, &routed)
                .await?;
            if pg_try_copy_insert::<I::Model>(self.client, &refs).await? {
                self.models.run_after_insert(hook_ctx).await?;
                return Ok(<<I::Model as Model>::AutoIncrementKeyType>::default());
            }

            let sql = self.to_sql()?;
            for statement in &sql.statements {
                let rust_types = statement.param_rust_types.as_deref().unwrap_or(&[]);
                pg_execute_with_types(self.client, &statement.sql, &statement.params, rust_types)
                    .await?;
            }
            self.models.run_after_insert(hook_ctx).await?;
            return Ok(<<I::Model as Model>::AutoIncrementKeyType>::default());
        }

        let sql = self.to_sql()?;
        if sql.statements.is_empty() {
            return Ok(<<I::Model as Model>::AutoIncrementKeyType>::default());
        }
        let hook_ctx = HookContext::new(HookOperation::Insert).transaction();
        self.models.run_before_insert(hook_ctx).await?;
        {
            let refs = self.models.as_refs();
            let routed = common_helpers::routed_insert_table_name::<I::Model>(
                DbType::PostgreSQL,
                &refs,
            )?;
            ensure_routed_table_on_client::<I::Model>(self.client, DbType::PostgreSQL, &routed)
                .await?;
        }
        let has_auto_increment = I::Model::COLUMN_SCHEMA.iter().any(|c| c.is_auto_increment);
        let result = if has_auto_increment {
            let statement = &sql.statements[0];
            let rust_types = statement.param_rust_types.as_deref().unwrap_or(&[]);
            let rows =
                pg_query_with_types(self.client, &statement.sql, &statement.params, rust_types)
                    .await?;
            let row = match rows.first() {
                Some(row) => row,
                None => return Ok(<<I::Model as Model>::AutoIncrementKeyType>::default()),
            };
            // 根据列类型读取自增主键值（SERIAL = INT4, BIGSERIAL = INT8）
            let id: i64 = match *row.columns()[0].type_() {
                Type::INT2 => row.try_get::<_, i16>(0)? as i64,
                Type::INT4 => row.try_get::<_, i32>(0)? as i64,
                Type::INT8 => row.try_get::<_, i64>(0)?,
                _ => {
                    return Err(crate::ormer_error!(
                        "Unexpected column type for auto-increment key: {}",
                        row.columns()[0].type_()
                    ));
                }
            };
            common_helpers::convert_auto_increment_key::<<I::Model as Model>::AutoIncrementKeyType>(
                id,
            )
        } else {
            for statement in &sql.statements {
                let rust_types = statement.param_rust_types.as_deref().unwrap_or(&[]);
                pg_execute_with_types(self.client, &statement.sql, &statement.params, rust_types)
                    .await?;
            }
            Ok(<<I::Model as Model>::AutoIncrementKeyType>::default())
        }?;

        self.models.run_after_insert(hook_ctx).await?;
        Ok(result)
    }
}

/// 事务中的插入或更新执行器
pub struct TransactionInsertOrUpdateExecutor<'a, I: crate::model::Insertable> {
    client: &'a tokio_postgres::Client,
    models: I,
    _marker: std::marker::PhantomData<I::Model>,
}

impl<'a, I: crate::model::Insertable + Send + Sync> TransactionInsertOrUpdateExecutor<'a, I> {
    pub fn to_sql(&self) -> crate::Result<SqlStatement> {
        let refs = self.models.as_refs();
        if refs.is_empty() {
            return Ok(SqlStatement::batch(DbType::PostgreSQL, Vec::new()));
        }
        // 与非事务版一致：自增主键已设置的行携带主键冲突更新，未设置的行由序列生成；
        // TimescaleDB/PG 拆表模型写入路由子表
        let routed = common_helpers::routed_insert_table_name::<I::Model>(
            DbType::PostgreSQL,
            &refs,
        )?;
        let statements =
            common_helpers::build_auto_increment_aware_upsert_statements::<I::Model>(
                DbType::PostgreSQL,
                "INSERT INTO",
                &routed,
                &refs,
                |sql, columns| common_helpers::append_standard_upsert_clause::<I::Model>(DbType::PostgreSQL, sql, columns),
            )?;

        Ok(SqlStatement::batch(
            DbType::PostgreSQL,
            statements
                .into_iter()
                .map(|statement| {
                    let rust_types = pg_upsert_param_rust_types::<I::Model>(
                        statement.row_count,
                        &statement.columns,
                    );
                    SingleSqlStatement::new(statement.sql, statement.params)
                        .with_param_rust_types(rust_types)
                })
                .collect(),
        ))
    }

    pub async fn execute(mut self) -> crate::Result<()> {
        let sql = self.to_sql()?;
        if sql.statements.is_empty() {
            return Ok(());
        }
        let hook_ctx = HookContext::new(HookOperation::Insert).transaction();
        self.models.run_before_insert(hook_ctx).await?;
        {
            let refs = self.models.as_refs();
            let routed = common_helpers::routed_insert_table_name::<I::Model>(
                DbType::PostgreSQL,
                &refs,
            )?;
            ensure_routed_table_on_client::<I::Model>(self.client, DbType::PostgreSQL, &routed)
                .await?;
        }
        for statement in &sql.statements {
            let rust_types = statement.param_rust_types.as_deref().unwrap_or(&[]);
            pg_execute_with_types(self.client, &statement.sql, &statement.params, rust_types)
                .await?;
        }
        self.models.run_after_insert(hook_ctx).await?;
        Ok(())
    }
}

/// 事务中的插入或忽略执行器
pub struct TransactionInsertOrIgnoreExecutor<'a, I: crate::model::Insertable> {
    client: &'a tokio_postgres::Client,
    models: I,
    _marker: std::marker::PhantomData<I::Model>,
}

impl<'a, I: crate::model::Insertable + Send + Sync> TransactionInsertOrIgnoreExecutor<'a, I> {
    pub fn to_sql(&self) -> crate::Result<SqlStatement> {
        let refs = self.models.as_refs();
        if refs.is_empty() {
            return Ok(SqlStatement::batch(DbType::PostgreSQL, Vec::new()));
        }
        // 按绑定参数上限分块（与 execute 路径同源），参数类型按块内行数推导；
        // TimescaleDB/PG 拆表模型写入路由子表
        let routed = common_helpers::routed_insert_table_name::<I::Model>(
            DbType::PostgreSQL,
            &refs,
        )?;
        let statements = build_pg_insert_or_ignore_statements::<I::Model>(&routed, &refs)?;

        Ok(SqlStatement::batch(
            DbType::PostgreSQL,
            statements
                .into_iter()
                .map(|statement| {
                    let rust_types = pg_upsert_param_rust_types::<I::Model>(
                        statement.row_count,
                        &I::Model::insert_columns(),
                    );
                    SingleSqlStatement::new(statement.sql, statement.params)
                        .with_param_rust_types(rust_types)
                })
                .collect(),
        ))
    }

    pub async fn execute(mut self) -> crate::Result<()> {
        let sql = self.to_sql()?;
        if sql.statements.is_empty() {
            return Ok(());
        }
        let hook_ctx = HookContext::new(HookOperation::Insert).transaction();
        self.models.run_before_insert(hook_ctx).await?;
        {
            let refs = self.models.as_refs();
            let routed = common_helpers::routed_insert_table_name::<I::Model>(
                DbType::PostgreSQL,
                &refs,
            )?;
            ensure_routed_table_on_client::<I::Model>(self.client, DbType::PostgreSQL, &routed)
                .await?;
        }
        // 分块语句逐条执行（to_sql 可能产出多块）
        for statement in &sql.statements {
            let rust_types = statement.param_rust_types.as_deref().unwrap_or(&[]);
            pg_execute_with_types(self.client, &statement.sql, &statement.params, rust_types)
                .await?;
        }
        self.models.run_after_insert(hook_ctx).await?;
        Ok(())
    }
}

impl<'a> Transaction<'a> {
    /// 事务专用连接视图（commit/rollback/drop 消费句柄后不可再用）
    fn client(&self) -> &tokio_postgres::Client {
        self.conn
            .as_deref()
            .expect("transaction connection already consumed")
    }

    /// 取出事务专用连接（发出 COMMIT/ROLLBACK 后归还池）
    fn take_conn(&mut self) -> PgClientHandle {
        self.conn
            .take()
            .expect("transaction connection already consumed")
    }

    pub(crate) async fn exec_raw(&mut self, sql: &str, params: Vec<Value>) -> crate::Result<u64> {
        pg_execute_untyped(self.client(), sql, &params).await
    }

    /// 事务级咨询锁（`SELECT pg_advisory_xact_lock($1)`），事务结束自动
    /// 释放。参数绑定 i64（PG advisory lock 的单键形态）；必须带 i64 类型
    /// 提示，否则 $1 被推断为 int8 而无提示小整数会绑成 i32，驱动层报
    /// i32/int8 不兼容。
    pub(crate) async fn advisory_xact_lock(&self, key: i64) -> crate::Result<()> {
        pg_execute_with_types(
            self.client(),
            "SELECT pg_advisory_xact_lock($1)",
            &[Value::Integer(key)],
            &["i64"],
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn select_raw<V, C>(&self, sql: &str, params: Vec<Value>) -> crate::Result<C>
    where
        V: crate::model::FromRowValues,
        C: FromIterator<V>,
    {
        let rows = pg_query_untyped(self.client(), sql, &params).await?;
        let mut results = Vec::new();
        for row in rows {
            results.push(pg_decode_row_values_from_row(&row, row.columns().len())?);
        }
        Ok(results.into_iter().collect())
    }

    /// 提交事务（结束后连接归还 bb8 池）
    pub async fn commit(mut self) -> crate::Result<()> {
        if self.state.is_closed() {
            return Err(crate::ormer_error!(
                "Transaction already committed or rolled back".to_string(),
            ));
        }
        let conn = self.take_conn();
        let result = traced_pg_execute_empty(&conn, "COMMIT").await;
        drop(conn);
        // COMMIT 失败时服务端事务同样已终止；关闭状态避免 Drop 兜底重复回滚
        self.state = if result.is_ok() {
            common_helpers::TransactionState::Committed
        } else {
            common_helpers::TransactionState::RolledBack
        };
        result.map(|_| ())
    }

    /// 回滚事务（结束后连接归还 bb8 池）
    pub async fn rollback(mut self) -> crate::Result<()> {
        if self.state.is_closed() {
            return Err(crate::ormer_error!(
                "Transaction already committed or rolled back".to_string(),
            ));
        }
        let conn = self.take_conn();
        let result = traced_pg_execute_empty(&conn, "ROLLBACK").await;
        drop(conn);
        self.state = common_helpers::TransactionState::RolledBack;
        result.map(|_| ())
    }

    /// 关闭并回滚事务
    pub async fn close(self) -> crate::Result<()> {
        self.rollback().await
    }

    /// 创建 Select 查询执行器
    pub fn select<T: Model>(&self) -> SelectExecutor<'_, T> {
        SelectExecutor {
            select: Select::<T>::new(),
            client: self.client(),
            _marker: PhantomData,
        }
    }

    /// 创建分组聚合查询执行器
    pub fn select_column<T: Model, V>(&self) -> ProjectionSelectExecutor<'_, T, V> {
        ProjectionSelectExecutor {
            select: ProjectionSelect::<T, V>::new(),
            client: self.client(),
            _marker: PhantomData,
        }
    }

    /// 创建 Delete 执行器
    pub fn delete<T: WritableModel>(&self) -> DeleteExecutor<'_, T> {
        DeleteExecutor {
            filters: Vec::new(),
            versioned: false,
            table_route: crate::model::TableRoute::new(),
            // 事务只在 PostgreSQL 连接上存在（QuestDB transactions=false）
            db_type: DbType::PostgreSQL,
            client: self.client(),
            _marker: PhantomData,
        }
    }

    /// 创建 Update 执行器
    pub fn update<T: WritableModel>(&self) -> UpdateExecutor<'_, T> {
        UpdateExecutor {
            sets: Vec::new(),
            filters: Vec::new(),
            model_updates: Vec::new(),
            table_route: crate::model::TableRoute::new(),
            client: self.client(),
            // 事务不可能建立在 QuestDB 连接上（begin 已拒绝），仅为类型完备
            db_type: DbType::PostgreSQL,
            _marker: PhantomData,
        }
    }

    /// 插入记录 - 返回执行器
    pub fn insert<I: crate::model::Insertable>(
        &mut self,
        models: I,
    ) -> TransactionInsertExecutor<'_, I> {
        TransactionInsertExecutor {
            client: self.client(),
            models,
            conflict: None,
            _marker: std::marker::PhantomData,
        }
    }

    /// 插入或更新记录 - 返回执行器
    pub fn insert_or_update<I: crate::model::Insertable>(
        &mut self,
        models: I,
    ) -> TransactionInsertOrUpdateExecutor<'_, I> {
        TransactionInsertOrUpdateExecutor {
            client: self.client(),
            models,
            _marker: std::marker::PhantomData,
        }
    }

    /// 插入或忽略记录 - 返回执行器（存在重复主键时忽略）
    pub fn insert_or_ignore<I: crate::model::Insertable>(
        &mut self,
        models: I,
    ) -> TransactionInsertOrIgnoreExecutor<'_, I> {
        TransactionInsertOrIgnoreExecutor {
            client: self.client(),
            models,
            _marker: std::marker::PhantomData,
        }
    }

    /// 批量插入或更新记录（遇到重复键时更新；自增感知 + 按参数上限分块，
    /// 与非事务版共用 `build_auto_increment_aware_upsert_statements`）
    pub async fn insert_or_update_batch<T: Model>(&self, models: &[&T]) -> crate::Result<()> {
        if models.is_empty() {
            return Ok(());
        }

        // INSERT INTO table (cols) VALUES (...), (...) ON CONFLICT (primary_keys) DO UPDATE SET ...
        // 自增主键已设置的行携带主键冲突更新，未设置的行由序列生成；
        // TimescaleDB/PG 拆表模型写入路由子表
        let routed = common_helpers::routed_insert_table_name::<T>(DbType::PostgreSQL, models)?;
        ensure_routed_table_on_client::<T>(self.client(), DbType::PostgreSQL, &routed).await?;
        let statements = common_helpers::build_auto_increment_aware_upsert_statements::<T>(
            DbType::PostgreSQL,
            "INSERT INTO",
            &routed,
            models,
            |sql, columns| common_helpers::append_standard_upsert_clause::<T>(DbType::PostgreSQL, sql, columns),
        )?;
        for statement in statements {
            let rust_types =
                pg_upsert_param_rust_types::<T>(statement.row_count, &statement.columns);
            pg_execute_with_types(self.client(), &statement.sql, &statement.params, &rust_types)
                .await?;
        }

        Ok(())
    }
}

/// LEFT JOIN 查询执行器
pub struct LeftJoinedSelectExecutor<'a, T: Model, J: Model> {
    select: LeftJoinedSelect<T, J>,
    client: &'a tokio_postgres::Client,
    _marker: PhantomData<(T, J)>,
}

/// INNER JOIN 查询执行器
pub struct InnerJoinedSelectExecutor<'a, T: Model, J: Model> {
    select: InnerJoinedSelect<T, J>,
    client: &'a tokio_postgres::Client,
    _marker: PhantomData<(T, J)>,
}

/// RIGHT JOIN 查询执行器
pub struct RightJoinedSelectExecutor<'a, T: Model, J: Model> {
    select: RightJoinedSelect<T, J>,
    client: &'a tokio_postgres::Client,
    _marker: PhantomData<(T, J)>,
}

/// Select 查询执行器
pub struct SelectExecutor<'a, T: Model> {
    select: Select<T>,
    client: &'a tokio_postgres::Client,
    _marker: PhantomData<T>,
}

/// Projection 查询执行器（字段投影与分组聚合合一）
pub struct ProjectionSelectExecutor<'a, T: Model, V> {
    select: ProjectionSelect<T, V>,
    client: &'a tokio_postgres::Client,
    _marker: PhantomData<(T, V)>,
}

#[deprecated(
    since = "0.2.12",
    note = "MappedSelectExecutor 已合并为 ProjectionSelectExecutor，请改用 ProjectionSelectExecutor"
)]
pub type MappedSelectExecutor<'a, T, V> = ProjectionSelectExecutor<'a, T, V>;

#[deprecated(
    since = "0.2.12",
    note = "GroupedSelectExecutor 已合并为 ProjectionSelectExecutor，请改用 ProjectionSelectExecutor"
)]
pub type GroupedSelectExecutor<'a, T, V> = ProjectionSelectExecutor<'a, T, V>;

impl<'a, T: Model, V> ProjectionSelectExecutor<'a, T, V> {
    /// 生成子查询SQL和参数
    pub fn to_subquery_sql(&self) -> crate::Result<(String, Vec<crate::model::Value>)> {
        self.select.try_to_sql_with_params(DbType::PostgreSQL)
    }

    /// 执行查询并收集结果
    pub fn collect<C: FromIterator<V> + 'static>(&self) -> ProjectionCollectFuture<'a, T, V, C>
    where
        T: 'static,
        V: crate::model::FromRowValues + 'static,
    {
        ProjectionCollectFuture {
            executor: self.clone_with_client(),
            _marker: PhantomData,
        }
    }

    pub fn as_model<R: Model>(self) -> crate::query::builder::DerivedSelect<R>
    where
        T: Send + Sync + 'static,
        V: Send + Sync + 'static,
    {
        self.select.as_model::<R>()
    }

    /// 添加 GROUP BY 字段
    pub fn group_by<F, G>(self, f: F) -> Self
    where
        F: FnOnce(<T as Model>::Where) -> G,
        G: crate::query::builder::GroupByColumns,
    {
        Self {
            select: self.select.group_by(f),
            client: self.client,
            _marker: PhantomData,
        }
    }

    /// 添加 HAVING 条件
    pub fn having<F, W>(self, f: F) -> Self
    where
        F: FnOnce(<T as Model>::Where) -> W,
        W: Into<crate::query::builder::WhereExpr>,
    {
        Self {
            select: self.select.having(f),
            client: self.client,
            _marker: PhantomData,
        }
    }

    /// 添加 WHERE 条件（分组前过滤）
    pub fn filter<F, W>(self, f: F) -> Self
    where
        F: FnOnce(T::Where) -> W,
        W: Into<crate::query::builder::WhereExpr>,
    {
        Self {
            select: self.select.filter(f),
            client: self.client,
            _marker: PhantomData,
        }
    }

    /// 克隆executor（保持相同的client引用）
    pub fn clone_with_client(&self) -> Self {
        Self {
            select: self.select.clone(),
            client: self.client,
            _marker: PhantomData,
        }
    }
}

/// Projection 收集 Future（字段投影与分组聚合合一）
pub struct ProjectionCollectFuture<'a, T: Model, V, C> {
    executor: ProjectionSelectExecutor<'a, T, V>,
    _marker: PhantomData<(T, V, C)>,
}

#[deprecated(
    since = "0.2.12",
    note = "MappedCollectFuture 已合并为 ProjectionCollectFuture，请改用 ProjectionCollectFuture"
)]
pub type MappedCollectFuture<'a, T, V, C> = ProjectionCollectFuture<'a, T, V, C>;

#[deprecated(
    since = "0.2.12",
    note = "GroupedCollectFuture 已合并为 ProjectionCollectFuture，请改用 ProjectionCollectFuture"
)]
pub type GroupedCollectFuture<'a, T, V, C> = ProjectionCollectFuture<'a, T, V, C>;

impl<
    'a,
    T: Model + 'static + Send,
    V: crate::model::FromRowValues + 'static + Send,
    C: FromIterator<V> + 'static,
> std::future::IntoFuture for ProjectionCollectFuture<'a, T, V, C>
{
    type Output = crate::Result<C>;
    type IntoFuture =
        std::pin::Pin<Box<dyn std::future::Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            if self.executor.select.is_grouped() {
                // 分组聚合路径（与原 GroupedCollectFuture 完全一致）
                let (sql, params) = self
                    .executor
                    .select
                    .try_to_sql_with_params(DbType::PostgreSQL)?;

                // 对于PostgreSQL,我们需要智能地转换参数类型
                // 如果SQL中包含::bigint(通常在HAVING子句中),使用i64
                // 否则使用i32
                let use_i64 = sql.contains("::bigint");

                let integer_rust_type = if use_i64 { "i64" } else { "i32" };

                let pg_params = values_to_params_with_integer_hint(&params, integer_rust_type);

                let param_refs = pg_param_refs(&pg_params);

                let rows = self
                    .executor
                    .client
                    .query(&sql, &param_refs)
                    .trace()
                    .await?;

                let mut results = Vec::new();
                let column_count = self.executor.select.column_count();
                for row in rows {
                    let v = pg_decode_row_values_from_row(&row, column_count)?;
                    results.push(v);
                }

                Ok(results.into_iter().collect())
            } else {
                // 无分组路径（与原 MappedCollectFuture 完全一致）
                let param_rust_types = self.executor.select.param_rust_types();
                let (sql, params) = self
                    .executor
                    .select
                    .try_to_sql_with_params(DbType::PostgreSQL)?;
                let rows = pg_query_for_query(
                    self.executor.client,
                    &sql,
                    &params,
                    &param_rust_types,
                )
                .await?;

                let mut results = Vec::new();
                for row in rows {
                    let v = pg_decode_row_values_from_row(&row, row.columns().len())?;
                    results.push(v);
                }

                Ok(results.into_iter().collect())
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_schema_sql_only_for_schema_qualified_tables() {
        assert_eq!(
            create_schema_sql_if_qualified(DbType::PostgreSQL, "ticket.tickets").as_deref(),
            Some("CREATE SCHEMA IF NOT EXISTS ticket"),
        );
        // 非保留字 schema 不加引号
        assert_eq!(
            create_schema_sql_if_qualified(DbType::PostgreSQL, "auth.schema_table_users").as_deref(),
            Some("CREATE SCHEMA IF NOT EXISTS auth"),
        );
        assert_eq!(
            create_schema_sql_if_qualified(DbType::PostgreSQL, "collect.collect_exception_logs")
                .as_deref(),
            Some("CREATE SCHEMA IF NOT EXISTS collect"),
        );
        // 无 schema 前缀 / QuestDB（无 schema 概念）/ 空前缀
        assert!(create_schema_sql_if_qualified(DbType::PostgreSQL, "tickets").is_none());
        #[cfg(feature = "questdb")]
        assert!(create_schema_sql_if_qualified(DbType::QuestDB, "ticket.tickets").is_none());
        assert!(create_schema_sql_if_qualified(DbType::PostgreSQL, ".tickets").is_none());
    }

    #[test]
    fn create_schema_sql_skipped_after_schema_marked_ensured() {
        // 未标记时正常生成
        assert_eq!(
            create_schema_sql_if_qualified(DbType::PostgreSQL, "ormer_cache_a.t").as_deref(),
            Some("CREATE SCHEMA IF NOT EXISTS ormer_cache_a"),
        );
        // 执行成功后记入全局缓存：同 schema 的表不再生成建 schema 语句
        mark_schema_ensured(DbType::PostgreSQL, "ormer_cache_a.t");
        assert!(create_schema_sql_if_qualified(DbType::PostgreSQL, "ormer_cache_a.t2").is_none());
        // 其他 schema 不受影响
        assert!(create_schema_sql_if_qualified(DbType::PostgreSQL, "ormer_cache_b.t").is_some());
    }

    struct CompositePkModel;

    impl Model for CompositePkModel {
        const TABLE_NAME: &'static str = "composite_pk_models";
        const COLUMNS: &'static [&'static str] = &["tenant_id", "user_id", "role"];
        const COLUMN_SCHEMA: &'static [crate::model::ColumnSchema] = &[];

        type AutoIncrementKeyType = ();
        type QueryBuilder = ();
        type Where = ();
        type Update = ();

        fn query() -> Self::QueryBuilder {}

        fn select() -> Self::QueryBuilder {}

        fn from_row(_row: &Row) -> crate::Result<Self> {
            unreachable!()
        }

        fn from_row_values(_values: &[Value]) -> crate::Result<Self> {
            unreachable!()
        }

        fn field_values(&self) -> Vec<Value> {
            Vec::new()
        }

        fn primary_key_columns() -> &'static [&'static str] {
            &["tenant_id", "user_id"]
        }

        fn primary_key_values(&self) -> Vec<Value> {
            Vec::new()
        }
    }

    /// 纯关联表：所有列都是主键，没有可更新的非主键列
    struct LinkPkModel;

    impl Model for LinkPkModel {
        const TABLE_NAME: &'static str = "link_table";
        const COLUMNS: &'static [&'static str] = &["left_id", "right_id"];
        const COLUMN_SCHEMA: &'static [crate::model::ColumnSchema] = &[];

        type AutoIncrementKeyType = ();
        type QueryBuilder = ();
        type Where = ();
        type Update = ();

        fn query() -> Self::QueryBuilder {}

        fn select() -> Self::QueryBuilder {}

        fn from_row(_row: &Row) -> crate::Result<Self> {
            unreachable!()
        }

        fn from_row_values(_values: &[Value]) -> crate::Result<Self> {
            unreachable!()
        }

        fn field_values(&self) -> Vec<Value> {
            Vec::new()
        }

        fn primary_key_columns() -> &'static [&'static str] {
            &["left_id", "right_id"]
        }

        fn primary_key_values(&self) -> Vec<Value> {
            Vec::new()
        }
    }

    #[test]
    fn upsert_clause_uses_all_primary_key_columns() {
        let mut sql =
            "INSERT INTO composite_pk_models (tenant_id, user_id, role) VALUES ($1, $2, $3)"
                .to_string();

        common_helpers::append_standard_upsert_clause::<CompositePkModel>(
            DbType::PostgreSQL,
            &mut sql,
            CompositePkModel::COLUMNS,
        )
        .unwrap();

        assert!(sql.contains("ON CONFLICT (tenant_id, user_id) DO UPDATE SET"));
        assert!(sql.contains("role = excluded.role"));
        assert!(!sql.contains("tenant_id = excluded.tenant_id"));
        assert!(!sql.contains("user_id = excluded.user_id"));
    }

    #[test]
    fn all_primary_key_model_upsert_falls_back_to_do_nothing() {
        // 纯关联表：全部列都是主键，DO UPDATE SET 后没有可赋值列，
        // 必须退化为 DO NOTHING 而不是拼出非法 SQL
        let mut sql =
            "INSERT INTO link_table (left_id, right_id) VALUES ($1, $2)".to_string();

        common_helpers::append_standard_upsert_clause::<LinkPkModel>(
            DbType::PostgreSQL,
            &mut sql,
            LinkPkModel::COLUMNS,
        )
        .unwrap();

        assert!(
            sql.ends_with("ON CONFLICT (left_id, right_id) DO NOTHING"),
            "{sql}"
        );
    }

    #[test]
    fn nullable_duration_null_is_bound_as_interval() {
        let params = values_to_params_with_types(&[Value::Null], &["std::time::Duration"]).unwrap();
        let mut out = BytesMut::new();

        let is_null = params[0]
            .to_sql_checked(&PgType::INTERVAL, &mut out)
            .unwrap();

        assert!(matches!(is_null, IsNull::Yes));
    }

    #[test]
    fn json_parameter_accepts_json_and_jsonb() {
        let value = Value::Json(serde_json::json!({ "role": "admin" }));
        for ty in [PgType::JSON, PgType::JSONB, PgType::UNKNOWN] {
            let param = pg_value_to_param(&value, Some("JsonValue"));
            let mut out = BytesMut::new();
            let is_null = param.to_sql_checked(&ty, &mut out).unwrap();
            assert!(matches!(is_null, IsNull::No));
            assert_eq!(out.as_ref(), br#"{"role":"admin"}"#);
        }
        assert!(PgJsonParam::accepts(&PgType::JSONB));
        assert!(!PgTextParam::accepts(&PgType::JSONB));
    }

    #[test]
    fn jsonb_binary_decode_strips_version_byte() {
        let raw = [1u8, b'{', b'"', b'a', b'"', b':', b'1', b'}'];
        let decoded = PgJsonText::from_sql(&PgType::JSONB, &raw).unwrap();
        assert_eq!(decoded.0, serde_json::json!({ "a": 1 }));

        let raw_json = br#"{"a":1}"#;
        let decoded = PgJsonText::from_sql(&PgType::JSON, raw_json).unwrap();
        assert_eq!(decoded.0, serde_json::json!({ "a": 1 }));

        assert!(PgJsonText::accepts(&PgType::JSONB));
        assert!(!PgJsonText::accepts(&PgType::TEXT));
    }

    #[test]
    fn datetime_parameters_support_timestamp_and_timestamptz() {
        let value = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();

        for ty in [PgType::TIMESTAMP, PgType::TIMESTAMPTZ] {
            let mut out = BytesMut::new();
            let is_null = PgDateTimeParam(value)
                .to_sql_checked(&ty, &mut out)
                .unwrap();

            assert!(matches!(is_null, IsNull::No));
            assert!(!out.is_empty());
        }
    }

}

impl_backend_executor_methods!(SelectExecutor, client, &'a tokio_postgres::Client, Select);

impl<'a, T: Model> SelectExecutor<'a, T> {
    pub(crate) fn select_model<R: Model>(&self) -> SelectExecutor<'a, R> {
        SelectExecutor {
            select: Select::new().with_context_filters(self.select.context_filters()),
            client: self.client,
            _marker: PhantomData,
        }
    }

    /// 克隆executor（保持相同的client引用）
    pub fn clone_with_client(&self) -> Self {
        Self {
            select: self.select.clone(),
            client: self.client,
            _marker: PhantomData,
        }
    }

    /// 添加 LEFT JOIN 查询
    pub fn left_join<J: Model>(
        self,
        f: impl FnOnce(T::Where, J::Where) -> WhereExpr,
    ) -> LeftJoinedSelectExecutor<'a, T, J> {
        LeftJoinedSelectExecutor {
            select: self.select.left_join::<J>(f),
            client: self.client,
            _marker: PhantomData,
        }
    }

    /// 添加 INNER JOIN 查询
    pub fn inner_join<J: Model>(
        self,
        f: impl FnOnce(T::Where, J::Where) -> WhereExpr,
    ) -> InnerJoinedSelectExecutor<'a, T, J> {
        InnerJoinedSelectExecutor {
            select: self.select.inner_join::<J>(f),
            client: self.client,
            _marker: PhantomData,
        }
    }

    /// 添加 RIGHT JOIN 查询
    pub fn right_join<J: Model>(
        self,
        f: impl FnOnce(T::Where, J::Where) -> WhereExpr,
    ) -> RightJoinedSelectExecutor<'a, T, J> {
        RightJoinedSelectExecutor {
            select: self.select.right_join::<J>(f),
            client: self.client,
            _marker: PhantomData,
        }
    }

    pub fn left_join_derived<J: Model>(
        self,
        derived: crate::query::builder::DerivedSelect<J>,
        f: impl FnOnce(T::Where, J::Where) -> WhereExpr,
    ) -> LeftJoinedSelectExecutor<'a, T, J> {
        LeftJoinedSelectExecutor {
            select: self.select.left_join_derived::<J>(derived, f),
            client: self.client,
            _marker: PhantomData,
        }
    }

    pub fn inner_join_derived<J: Model>(
        self,
        derived: crate::query::builder::DerivedSelect<J>,
        f: impl FnOnce(T::Where, J::Where) -> WhereExpr,
    ) -> InnerJoinedSelectExecutor<'a, T, J> {
        InnerJoinedSelectExecutor {
            select: self.select.inner_join_derived::<J>(derived, f),
            client: self.client,
            _marker: PhantomData,
        }
    }

    pub fn right_join_derived<J: Model>(
        self,
        derived: crate::query::builder::DerivedSelect<J>,
        f: impl FnOnce(T::Where, J::Where) -> WhereExpr,
    ) -> RightJoinedSelectExecutor<'a, T, J> {
        RightJoinedSelectExecutor {
            select: self.select.right_join_derived::<J>(derived, f),
            client: self.client,
            _marker: PhantomData,
        }
    }

    /// 映射查询结果到自定义类型
    pub fn map_to<F, M>(self, f: F) -> ProjectionSelectExecutor<'a, T, M::Output>
    where
        F: FnOnce(T::Where) -> M,
        M: crate::query::builder::MapToResult,
    {
        let mapped_select = self.select.map_to(f);
        ProjectionSelectExecutor {
            select: mapped_select,
            client: self.client,
            _marker: PhantomData,
        }
    }

    /// 字段投影到 ViewModel（按目标视图列集合投影，典型用于跳过 blob 等大字段）
    pub fn map_to_view<V: crate::model::ViewModel>(
        self,
    ) -> ProjectionSelectExecutor<'a, T, V> {
        let mapped_select = self.select.map_to_view::<V>();
        ProjectionSelectExecutor {
            select: mapped_select,
            client: self.client,
            _marker: PhantomData,
        }
    }

    /// 忽略指定字段，查询时用默认常量替代真实列值
    pub fn ignore<F, M>(self, f: F) -> Self
    where
        F: FnOnce(T::Where) -> M,
        M: crate::query::builder::MapToResult,
    {
        Self {
            select: self.select.ignore(f),
            client: self.client,
            _marker: PhantomData,
        }
    }

    /// 选择列（支持聚合函数）- 转换为分组查询
    pub fn select_column<F, V>(self, f: F) -> ProjectionSelectExecutor<'a, T, V>
    where
        F: FnOnce(T::Where) -> V,
        V: crate::query::builder::SelectColumnResult,
    {
        let grouped_select = self.select.select_column(f);
        ProjectionSelectExecutor {
            select: grouped_select,
            client: self.client,
            _marker: PhantomData,
        }
    }

    /// 执行查询并收集结果
    pub fn collect<C: FromIterator<T> + 'static>(&self) -> CollectFuture<'a, T, C> {
        CollectFuture {
            executor: self.clone_with_client(),
            _marker: PhantomData,
        }
    }

    /// 执行查询并返回第一条记录
    pub fn first(self) -> FirstFuture<'a, T> {
        FirstFuture { executor: self }
    }

    /// COUNT 聚合函数
    pub fn count<F, C>(self, f: F) -> AggregateFuture<'a, T, usize>
    where
        F: FnOnce(<T as Model>::Where) -> crate::query::builder::TypedColumn<C, T>,
    {
        let aggregate_select = self.select.count(f);
        AggregateFuture {
            aggregate_select,
            client: self.client,
            _marker: PhantomData,
        }
    }

    /// SUM 聚合函数
    pub fn sum<F, C>(self, f: F) -> AggregateFuture<'a, T, C::Output>
    where
        F: FnOnce(<T as Model>::Where) -> crate::query::builder::TypedColumn<C, T>,
        C: crate::query::builder::AggregateResultType + 'static,
    {
        let aggregate_select = self.select.sum(f);
        AggregateFuture {
            aggregate_select,
            client: self.client,
            _marker: PhantomData,
        }
    }

    /// AVG 聚合函数
    pub fn avg<F, C>(self, f: F) -> AggregateFuture<'a, T, Option<f64>>
    where
        F: FnOnce(<T as Model>::Where) -> crate::query::builder::TypedColumn<C, T>,
        C: crate::query::builder::AggregateResultType + 'static,
    {
        let aggregate_select = self.select.avg(f);
        AggregateFuture {
            aggregate_select,
            client: self.client,
            _marker: PhantomData,
        }
    }

    /// MAX 聚合函数
    pub fn max<F, C>(self, f: F) -> AggregateFuture<'a, T, C::Output>
    where
        F: FnOnce(<T as Model>::Where) -> crate::query::builder::TypedColumn<C, T>,
        C: crate::query::builder::AggregateResultType + 'static,
    {
        let aggregate_select = self.select.max(f);
        AggregateFuture {
            aggregate_select,
            client: self.client,
            _marker: PhantomData,
        }
    }

    /// MIN 聚合函数
    pub fn min<F, C>(self, f: F) -> AggregateFuture<'a, T, C::Output>
    where
        F: FnOnce(<T as Model>::Where) -> crate::query::builder::TypedColumn<C, T>,
        C: crate::query::builder::AggregateResultType + 'static,
    {
        let aggregate_select = self.select.min(f);
        AggregateFuture {
            aggregate_select,
            client: self.client,
            _marker: PhantomData,
        }
    }

    /// 添加关联表查询
    /// select::<User>().from::<User, Role>()
    pub fn from<R: Model>(self) -> RelatedSelectExecutor<'a, T, R>
    {
        RelatedSelectExecutor {
            select: self.select.from::<R>(),
            client: self.client,
            _marker: PhantomData,
        }
    }

    /// 添加关联表查询（支持3个表）
    /// select::<User>().from3::<User, Role, Permission>()
    pub fn from3<R1: Model, R2: Model>(self) -> MultiTableSelectExecutor<'a, T, R1, R2>
    {
        MultiTableSelectExecutor {
            select: self.select.from3::<R1, R2>(),
            client: self.client,
            _marker: PhantomData,
        }
    }

    /// 添加关联表查询（支持4个表）
    /// select::<User>().from4::<User, Role, Permission, Department>()
    pub fn from4<R1: Model, R2: Model, R3: Model>(
        self,
    ) -> FourTableSelectExecutor<'a, T, R1, R2, R3>
    {
        FourTableSelectExecutor {
            select: self.select.from4::<R1, R2, R3>(),
            client: self.client,
            _marker: PhantomData,
        }
    }
}

/// Collect future - 允许 .collect::<Vec<_>>().await 语法
pub struct CollectFuture<'a, T: Model, C: FromIterator<T>> {
    executor: SelectExecutor<'a, T>,
    _marker: PhantomData<C>,
}

/// First future for单条记录查询
pub struct FirstFuture<'a, T: Model> {
    executor: SelectExecutor<'a, T>,
}

/// Aggregate future for聚合函数执行
pub struct AggregateFuture<'a, T: Model, R> {
    aggregate_select: crate::query::builder::AggregateSelect<T, R>,
    client: &'a tokio_postgres::Client,
    _marker: PhantomData<(T, R)>,
}

impl<'a, T: Model + 'static + Send, R: crate::model::FromValue + 'static + Send>
    std::future::IntoFuture for AggregateFuture<'a, T, R>
{
    type Output = crate::Result<R>;
    type IntoFuture =
        std::pin::Pin<Box<dyn std::future::Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let (mut sql, params) =
                self.aggregate_select.try_to_sql_with_params(DbType::PostgreSQL)?;

            // 对于 AVG 聚合,PostgreSQL 返回 NUMERIC 类型,需要 CAST 为 FLOAT8
            // 这样可以避免 tokio-postgres 不支持 NUMERIC 类型的问题
            if sql.contains("SELECT AVG(") {
                // 在 AVG 函数的闭括号后添加 ::FLOAT8
                // 找到 "AVG(column_name)" 并替换为 "AVG(column_name)::FLOAT8"
                if let Some(avg_start) = sql.find("AVG(") {
                    if let Some(paren_end) = sql[avg_start..].find(')') {
                        let insert_pos = avg_start + paren_end + 1;
                        sql.insert_str(insert_pos, "::FLOAT8");
                    }
                }
            }

            let pg_params = values_to_params_auto_integer(&params);

            let params_ref = pg_param_refs(&pg_params);

            let row = self.client.query_one(&sql, &params_ref).trace().await?;

            // 获取第一列的值
            use tokio_postgres::types::Type;
            let column_type = row.columns()[0].type_();

            // 根据类型获取值
            let ormer_value = match *column_type {
                Type::INT2 => {
                    let val: Option<i16> =
                        row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;
                    val.map(|v| crate::model::Value::Integer(v as i64))
                        .unwrap_or(crate::model::Value::Null)
                }
                Type::INT4 => {
                    let val: Option<i32> =
                        row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;
                    val.map(|v| crate::model::Value::Integer(v as i64))
                        .unwrap_or(crate::model::Value::Null)
                }
                Type::INT8 => {
                    let val: Option<i64> =
                        row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;
                    val.map(crate::model::Value::Integer)
                        .unwrap_or(crate::model::Value::Null)
                }
                Type::INTERVAL => {
                    let val: Option<PgInterval> =
                        row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;
                    val.map(|v| crate::model::Value::Duration(from_postgres_interval(v)))
                        .unwrap_or(crate::model::Value::Null)
                }
                Type::UUID => {
                    let val: Option<uuid::Uuid> =
                        row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;
                    val.map(crate::model::Value::Uuid)
                        .unwrap_or(crate::model::Value::Null)
                }
                Type::FLOAT4 => {
                    let val: Option<f32> =
                        row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;
                    val.map(|v| crate::model::Value::Real(v as f64))
                        .unwrap_or(crate::model::Value::Null)
                }
                Type::FLOAT8 => {
                    let val: Option<f64> =
                        row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;
                    val.map(crate::model::Value::Real)
                        .unwrap_or(crate::model::Value::Null)
                }
                Type::NUMERIC => {
                    let val_result: Result<Option<PgNumericText>, _> = row.try_get(0);
                    match val_result {
                        Ok(Some(v)) => crate::model::Value::BigDecimal(v.0),
                        Ok(None) => crate::model::Value::Null,
                        Err(_) => crate::model::Value::Null,
                    }
                }
                Type::TEXT | Type::VARCHAR => {
                    let val: Option<String> =
                        row.try_get(0).trace_for("tokio_postgres::Row::try_get")?;
                    val.map(crate::model::Value::Text)
                        .unwrap_or(crate::model::Value::Null)
                }
                _ => crate::model::Value::Null,
            };

            // 使用 FromValue 转换为目标类型
            R::from_value(&ormer_value)
        })
    }
}

impl<'a, T: Model + 'static + Send, C: FromIterator<T> + 'static> std::future::IntoFuture
    for CollectFuture<'a, T, C>
{
    type Output = crate::Result<C>;
    type IntoFuture =
        std::pin::Pin<Box<dyn std::future::Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move { self.executor.collect_inner().await })
    }
}

impl<'a, T: Model + 'static + Send + std::marker::Sync> std::future::IntoFuture
    for FirstFuture<'a, T>
{
    type Output = crate::Result<Option<T>>;
    type IntoFuture =
        std::pin::Pin<Box<dyn std::future::Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let results: Vec<T> = self.executor.collect_inner().await?;
            Ok(results.into_iter().next())
        })
    }
}

impl<'a, T: Model> SelectExecutor<'a, T> {
    async fn collect_inner<C: FromIterator<T>>(self) -> crate::Result<C> {
        let (sql, params) = self.select.try_to_sql_with_params(DbType::PostgreSQL)?;
        let param_rust_types = self.select.param_rust_types();

        let rows = pg_query_for_query(self.client, &sql, &params, &param_rust_types).await?;

        let mut results = Vec::new();

        for row in rows {
            let model = pg_decode_model_from_row::<T>(&row)?;
            results.push(model);
        }

        Ok(results.into_iter().collect())
    }

    pub fn to_sql(&self) -> crate::Result<SqlStatement> {
        let (sql, params) = self.select.try_to_sql_with_params(DbType::PostgreSQL)?;
        let rust_types = self.select.param_rust_types();
        Ok(SqlStatement::batch(
            DbType::PostgreSQL,
            vec![SingleSqlStatement::new(sql, params).with_param_rust_types(rust_types)],
        ))
    }
}

/// Delete 执行器
pub struct DeleteExecutor<'a, T: Model> {
    filters: Vec<FilterExpr>,
    versioned: bool,
    /// TimescaleDB/PG 拆表路由值（`route_table` / `with_table_route` 注入）。
    table_route: crate::model::TableRoute,
    /// 运行时后端类型（PostgreSQL 或复用本连接的 QuestDB），驱动能力矩阵判定。
    db_type: DbType,
    client: &'a tokio_postgres::Client,
    _marker: PhantomData<T>,
}

impl<'a, T: Model> DeleteExecutor<'a, T> {
    /// 设置拆表路由键值（渲染 `{表名}_{路由值}` 子表名）。
    pub fn route_table(
        mut self,
        key: impl Into<String>,
        value: impl crate::model::TableRouteValue,
    ) -> Self {
        self.table_route.insert(key, value);
        self
    }

    /// 合并拆表路由（已有同名字段值不被覆盖）。
    pub fn with_table_route(mut self, route: crate::model::TableRoute) -> Self {
        self.table_route.merge_missing(route);
        self
    }

    /// 运行时后端类型，供统一层能力门控使用。
    pub(crate) fn db_type(&self) -> DbType {
        self.db_type
    }

    /// 添加 WHERE 条件
    pub fn filter<F, W>(mut self, f: F) -> Self
    where
        F: FnOnce(T::Where) -> W,
        W: Into<WhereExpr>,
    {
        let where_obj = T::Where::default();
        let expr = crate::query::filter::FilterExpr::from(f(where_obj).into());
        self.filters.push(expr);
        self
    }

    pub fn to_sql(&self) -> crate::Result<SqlStatement> {
        // 能力矩阵：QuestDB 连接 row_delete=false（统一层 Database::delete 已先行
        // 拦截为 Unsupported 变体，此处为直接使用后端 API 的防线）。
        crate::Capabilities::ensure(self.db_type, |caps| caps.row_delete, "row delete")?;
        let (sql, params) = self.build_sql_with_params();
        let rust_types = self.filter_param_rust_types();
        Ok(SqlStatement::batch(
            DbType::PostgreSQL,
            vec![
                SingleSqlStatement::new(sql, params)
                    .with_param_rust_types(rust_types)
                    .with_optimistic_lock(self.versioned, None),
            ],
        ))
    }

    pub fn model(mut self, model: &T) -> Self {
        self.filters
            .extend(common_helpers::model_delete_filters(model));
        self.versioned = T::version_info().is_some();
        if let Ok(route) = model.table_route() {
            self.table_route.merge_missing(route);
        }
        self
    }

    /// 执行删除操作并返回影响的行数
    pub async fn execute(self) -> crate::Result<u64> {
        <Self as SqlExecutor>::execute(self).await
    }

    /// 执行删除并返回被删除的行数据（PostgreSQL RETURNING 支持）
    ///
    /// 版本化模型（乐观锁）在语句命中 0 行时返回 `optimistic_lock_conflict`
    /// 错误（与 MSSQL 口径一致），不再静默返回空集合。
    pub async fn returning(self) -> crate::Result<Vec<T>> {
        let mut sql = self.to_sql()?;
        if sql.statements.is_empty() {
            return Ok(Vec::new());
        }

        let statement = &mut sql.statements[0];
        statement.sql = format!("{} RETURNING *", statement.sql);

        let rust_types = statement.param_rust_types.as_deref().unwrap_or(&[]);
        let rows =
            pg_query_with_types(self.client, &statement.sql, &statement.params, rust_types).await?;
        if statement.versioned && rows.is_empty() {
            return Err(common_helpers::optimistic_lock_conflict::<T>());
        }

        let mut results = Vec::new();
        for row in rows {
            let model = pg_decode_returning_model_from_row::<T>(&row)?;
            results.push(model);
        }

        Ok(results)
    }

    fn build_sql_with_params(&self) -> (String, Vec<Value>) {
        common_helpers::build_delete_sql_for_route::<T>(DbType::PostgreSQL, &self.table_route, &self.filters)
            .unwrap_or_else(|err| panic!("Failed to build delete SQL: {}", err))
    }

    fn filter_param_rust_types(&self) -> Vec<&'static str> {
        let mut rust_types = Vec::new();
        for filter in &self.filters {
            pg_collect_filter_param_rust_types::<T>(filter, &mut rust_types);
        }
        rust_types
    }
}

impl<'a, T: Model> SqlExecutor for DeleteExecutor<'a, T> {
    type Output = u64;

    fn to_sql(&self) -> crate::Result<SqlStatement> {
        DeleteExecutor::to_sql(self)
    }

    async fn execute_with_sql(self, sql: SqlStatement) -> crate::Result<Self::Output> {
        if sql.statements.is_empty() {
            return Ok(0);
        }

        let statement = &sql.statements[0];
        let rust_types = statement.param_rust_types.as_deref().unwrap_or(&[]);
        let result =
            pg_execute_with_types(self.client, &statement.sql, &statement.params, rust_types)
                .await?;
        if statement.versioned && result == 0 {
            return Err(common_helpers::optimistic_lock_conflict::<T>());
        }
        Ok(result)
    }
}

impl<'a, T: Model + 'static + Send> std::future::IntoFuture for DeleteExecutor<'a, T> {
    type Output = crate::Result<u64>;
    type IntoFuture =
        std::pin::Pin<Box<dyn std::future::Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move { self.execute().await })
    }
}

/// 生成 QuestDB 分区删除 SQL。`cutoff` 已由公共层对齐到建表分区单位边界，
/// 分区谓词只命中完整落在区间内的分区。
#[cfg(feature = "questdb")]
pub(crate) fn block_delete_questdb_sql<T: Model>(
    key: &common_helpers::BlockKey,
    range: &common_helpers::AlignedBlockRange,
) -> crate::Result<SqlStatement> {
    let db_type = DbType::QuestDB;
    let table = common_helpers::quote_table_name::<T>(db_type);
    let column = crate::model::quote_identifier(db_type, &key.time_column);
    let mut predicate = format!(
        "{} < '{}'",
        column,
        format_questdb_timestamp(range.end)
    );
    if let Some(start) = range.start {
        predicate = format!(
            "{} >= '{}' AND {}",
            column,
            format_questdb_timestamp(start),
            predicate
        );
    }
    Ok(SqlStatement::single(
        db_type,
        format!("ALTER TABLE {table} DROP PARTITION WHERE {predicate}"),
        Vec::new(),
    ))
}

/// 生成 TimescaleDB `drop_chunks` SQL（服务端整块语义，边界不做客户端对齐）。
pub(crate) fn block_delete_drop_chunks_sql<T: Model>(
    range: &common_helpers::AlignedBlockRange,
    route: &crate::model::TableRoute,
) -> crate::Result<SqlStatement> {
    let db_type = DbType::PostgreSQL;
    let routed = crate::model::routed_model_table_name_for_db::<T>(db_type, route)?;
    let table_name = routed.replace('\'', "''");
    let mut sql = format!(
        "SELECT drop_chunks(relation => '{table_name}'::regclass, older_than => $1::timestamptz"
    );
    let mut params = vec![Value::DateTime(range.end)];
    if let Some(start) = range.start {
        sql.push_str(", newer_than => $2::timestamptz");
        params.push(Value::DateTime(start));
    }
    sql.push(')');
    let rust_types = vec!["DateTime<Utc>"; params.len()];
    Ok(SqlStatement::batch(
        db_type,
        vec![SingleSqlStatement::new(sql, params)
            .with_param_rust_types(rust_types)],
    ))
}

/// 生成块删除回退（行删除）SQL：对齐边界上的 `DELETE ... WHERE`。
pub(crate) fn block_delete_fallback_sql<T: Model>(
    db_type: DbType,
    key: &common_helpers::BlockKey,
    range: &common_helpers::AlignedBlockRange,
    route: &crate::model::TableRoute,
) -> crate::Result<SqlStatement> {
    let filters = common_helpers::block_delete_fallback_filters(range, &key.time_column);
    let (sql, params) = common_helpers::build_delete_sql_for_route::<T>(db_type, route, &filters)?;
    let mut rust_types = Vec::new();
    for filter in &filters {
        pg_collect_filter_param_rust_types::<T>(filter, &mut rust_types);
    }
    Ok(SqlStatement::batch(
        db_type,
        vec![SingleSqlStatement::new(
            format!("/* block_delete_fallback */ {sql}"),
            params,
        )
        .with_param_rust_types(rust_types)],
    ))
}

#[cfg(feature = "questdb")]
fn format_questdb_timestamp(t: chrono::DateTime<chrono::Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

/// 按块删除执行器（PostgreSQL/TimescaleDB 与 QuestDB 共用）。
///
/// QuestDB 生成 `ALTER TABLE ... DROP PARTITION`；PostgreSQL 首次执行时探测
/// `timescaledb` 扩展（结果随连接缓存），已安装走 `drop_chunks` 并统计块数，
/// 未安装回退为对齐边界的行删除（SQL trace 带 `block_delete_fallback` 标注，
/// 不静默失败）。
pub struct BlockDeleteExecutor<'a, T: Model> {
    db_type: DbType,
    key: Option<common_helpers::BlockKey>,
    range: Option<common_helpers::BlockRange>,
    /// TimescaleDB/PG 拆表路由值（`route_table` / `with_table_route` 注入）。
    table_route: crate::model::TableRoute,
    client: &'a tokio_postgres::Client,
    timescaledb: &'a std::sync::OnceLock<bool>,
    _marker: PhantomData<T>,
}

impl<'a, T: Model> BlockDeleteExecutor<'a, T> {
    /// 设置拆表路由键值（渲染 `{表名}_{路由值}` 子表名）。
    pub fn route_table(
        mut self,
        key: impl Into<String>,
        value: impl crate::model::TableRouteValue,
    ) -> Self {
        self.table_route.insert(key, value);
        self
    }

    /// 合并拆表路由（已有同名字段值不被覆盖）。
    pub fn with_table_route(mut self, route: crate::model::TableRoute) -> Self {
        self.table_route.merge_missing(route);
        self
    }

    pub fn with_range(mut self, range: common_helpers::BlockRange) -> Self {
        self.range = Some(range);
        self
    }

    /// 输出规范 SQL 形态：QuestDB 为 `DROP PARTITION`，PostgreSQL 为
    /// `drop_chunks`（运行时无 timescaledb 扩展时 `execute` 会改走回退路径）。
    /// 对齐后为空区间时返回空语句（安全 no-op）。
    pub fn to_sql(&self) -> crate::Result<SqlStatement> {
        let Some((key, range)) = self.resolve_range()? else {
            return Ok(SqlStatement::batch(self.db_type, Vec::new()));
        };
        if self.db_type.is_questdb() {
            self.questdb_sql(&key, &range)
        } else {
            block_delete_drop_chunks_sql::<T>(&range, &self.table_route)
        }
    }

    /// 执行按块删除并返回结果。
    pub async fn execute(self) -> crate::Result<super::common::BlockDeleteResult> {
        let Some((key, range)) = self.resolve_range()? else {
            return Ok(super::common::BlockDeleteResult::default());
        };
        if self.db_type.is_questdb() {
            return self.execute_questdb(&key, &range).await;
        }

        if !self.detect_timescaledb().await? {
            // 未安装 timescaledb：对齐边界行删除回退，SQL 注释中标注回退路径
            let sql = block_delete_fallback_sql::<T>(self.db_type, &key, &range, &self.table_route)?;
            let rows = self.execute_statement(&sql).await?;
            return Ok(super::common::BlockDeleteResult {
                blocks_dropped: 0,
                rows_deleted: Some(rows),
            });
        }

        let sql = block_delete_drop_chunks_sql::<T>(&range, &self.table_route)?;
        // 先取删除前的块数，再执行 drop_chunks，最后取删除后的块数，
        // 两者之差才是本次删除掉的块数。
        let before = self.count_chunks().await;
        self.execute_statement(&sql).await?;
        let after = self.count_chunks().await;
        Ok(super::common::BlockDeleteResult {
            blocks_dropped: before.saturating_sub(after),
            rows_deleted: None,
        })
    }

    /// 执行预构建 SQL 并返回影响行数（DDL 语句返回 0）。
    pub(crate) async fn execute_with_sql(self, sql: SqlStatement) -> crate::Result<u64> {
        if sql.statements.is_empty() {
            return Ok(0);
        }
        self.execute_statement(&sql).await
    }

    #[cfg(feature = "questdb")]
    fn questdb_sql(
        &self,
        key: &common_helpers::BlockKey,
        range: &common_helpers::AlignedBlockRange,
    ) -> crate::Result<SqlStatement> {
        block_delete_questdb_sql::<T>(key, range)
    }

    #[cfg(feature = "questdb")]
    async fn execute_questdb(
        &self,
        key: &common_helpers::BlockKey,
        range: &common_helpers::AlignedBlockRange,
    ) -> crate::Result<super::common::BlockDeleteResult> {
        self.validate_questdb_designated_timestamp(&key.time_column).await?;
        let sql = self.questdb_sql(key, range)?;
        let statement_sql = questdb_nonce_sql(self.db_type, &sql.statements[0].sql);
        traced_pg_execute_empty(self.client, statement_sql.as_ref()).await?;
        Ok(super::common::BlockDeleteResult::default())
    }

    // 未启用 questdb feature 时连接不可能是 QuestDB，仅为类型完备保留
    #[cfg(not(feature = "questdb"))]
    fn questdb_sql(
        &self,
        _key: &common_helpers::BlockKey,
        _range: &common_helpers::AlignedBlockRange,
    ) -> crate::Result<SqlStatement> {
        Err(crate::OrmerError::UnsupportedFeature {
            backend: self.db_type,
            feature: "questdb block delete",
        })
    }

    #[cfg(not(feature = "questdb"))]
    async fn execute_questdb(
        &self,
        _key: &common_helpers::BlockKey,
        _range: &common_helpers::AlignedBlockRange,
    ) -> crate::Result<super::common::BlockDeleteResult> {
        Err(crate::OrmerError::UnsupportedFeature {
            backend: self.db_type,
            feature: "questdb block delete",
        })
    }

    fn missing_key_error(&self) -> crate::OrmerError {
        crate::OrmerError::UnsupportedFeature {
            backend: self.db_type,
            feature: "block delete (declare #[hypertable(Duration)] on the model's time column)",
        }
    }

    /// 解析分块声明与对齐后的区间；`None` 表示空区间（安全 no-op）。
    fn resolve_range(
        &self,
    ) -> crate::Result<Option<(common_helpers::BlockKey, common_helpers::AlignedBlockRange)>> {
        let key = self.key.clone().ok_or_else(|| self.missing_key_error())?;
        let range = self.range.ok_or_else(|| {
            crate::OrmerError::invalid_operation(
                "block delete requires before(), between() or retain()",
            )
        })?;
        Ok(common_helpers::AlignedBlockRange::align(
            range,
            key.unit,
            chrono::Utc::now(),
        )?
        .map(|range| (key, range)))
    }

    /// 探测 timescaledb 扩展（首次探测后随连接缓存）。
    async fn detect_timescaledb(&self) -> crate::Result<bool> {
        if let Some(&installed) = self.timescaledb.get() {
            return Ok(installed);
        }
        let installed: bool = self
            .client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'timescaledb')",
                &[],
            )
            .trace()
            .await?
            .try_get(0)
            .trace_for("tokio_postgres::Row::try_get")?;
        let _ = self.timescaledb.set(installed);
        Ok(installed)
    }

    /// QuestDB 只有 designated timestamp 表才有分区；删除前显式确认，
    /// 避免把普通表误当作分区表处理。
    #[cfg(feature = "questdb")]
    async fn validate_questdb_designated_timestamp(
        &self,
        _time_column: &str,
    ) -> crate::Result<()> {
        let table_name = T::table_name_for_db(self.db_type);
        let base_sql = "SELECT designatedTimestamp FROM tables() WHERE table_name = $1";
        let sql = questdb_nonce_sql(self.db_type, base_sql);
        let row = self
            .client
            .query_opt(sql.as_ref(), &[&table_name])
            .trace()
            .await?;
        let has_designated_timestamp = row
            .map(|row| row.try_get::<_, Option<String>>(0))
            .transpose()
            .trace_for("tokio_postgres::Row::try_get")?
            .flatten()
            .is_some_and(|column| !column.trim().is_empty());
        if !has_designated_timestamp {
            return Err(crate::OrmerError::UnsupportedFeature {
                backend: self.db_type,
                feature: "block delete (the QuestDB table has no designated timestamp; recreate it with #[hypertable(Duration)])",
            });
        }
        Ok(())
    }

    /// 统计目标超表当前块数（尽力而为，失败按 0 处理）。
    async fn count_chunks(&self) -> u64 {
        let table_name = crate::model::routed_model_table_name_for_db::<T>(
            self.db_type,
            &self.table_route,
        )
        .unwrap_or_else(|_| T::table_name_for_db(self.db_type).to_string());
        let count: Option<i64> = self
            .client
            .query_opt(
                "SELECT count(*) FROM _timescaledb_catalog.chunk c \
                 JOIN _timescaledb_catalog.hypertable h ON h.id = c.hypertable_id \
                 WHERE h.table_name = $1",
                &[&table_name],
            )
            .await
            .ok()
            .flatten()
            .and_then(|row| row.try_get::<_, i64>(0).ok());
        count.map(|value| value.max(0) as u64).unwrap_or(0)
    }

    async fn execute_statement(&self, sql: &SqlStatement) -> crate::Result<u64> {
        if sql.statements.is_empty() {
            return Ok(0);
        }
        let statement = &sql.statements[0];
        let rust_types = statement.param_rust_types.as_deref().unwrap_or(&[]);
        pg_execute_with_types(self.client, &statement.sql, &statement.params, rust_types).await
    }
}

/// Update 执行器
pub struct UpdateExecutor<'a, T: Model> {
    sets: Vec<UpdateAssignment>,
    filters: Vec<FilterExpr>,
    model_updates: ModelUpdateBatch,
    /// TimescaleDB/PG 拆表路由值（`route_table` / `with_table_route` 注入）。
    table_route: crate::model::TableRoute,
    client: &'a tokio_postgres::Client,
    db_type: DbType,
    _marker: PhantomData<T>,
}

impl<'a, T: Model> UpdateExecutor<'a, T> {
    /// 设置拆表路由键值（渲染 `{表名}_{路由值}` 子表名）。
    pub fn route_table(
        mut self,
        key: impl Into<String>,
        value: impl crate::model::TableRouteValue,
    ) -> Self {
        self.table_route.insert(key, value);
        self
    }

    /// 合并拆表路由（已有同名字段值不被覆盖）。
    pub fn with_table_route(mut self, route: crate::model::TableRoute) -> Self {
        self.table_route.merge_missing(route);
        self
    }

    /// 运行时后端类型（PostgreSQL 或复用本连接的 QuestDB），供统一层能力门控使用。
    pub(crate) fn db_type(&self) -> DbType {
        self.db_type
    }

    /// 添加 WHERE 条件
    pub fn filter<F, W>(mut self, f: F) -> Self
    where
        F: FnOnce(T::Where) -> W,
        W: Into<WhereExpr>,
    {
        let where_obj = T::Where::default();
        let expr = crate::query::filter::FilterExpr::from(f(where_obj).into());
        self.filters.push(expr);
        self
    }

    /// 设置要更新的字段
    pub fn set<F>(mut self, f: F) -> Self
    where
        F: FnOnce(&mut T::Update),
    {
        let mut update = T::Update::default();
        f(&mut update);
        self.sets
            .extend(<T::Update as crate::query::update::UpdateFields>::assignments(&update));
        self
    }

    /// 从模型实例设置所有非主键字段，并自动添加主键作为 WHERE 条件
    ///
    /// ```ignore
    /// let user = User { id: 1, name: "Bob".into(), age: 25, email: Some("bob@test.com".into()) };
    /// db.update::<User>().set_model(&user).execute().await?;
    /// ```
    pub fn set_model(mut self, model: &T) -> Self {
        if let Some(plan) = common_helpers::model_update_plan(model, None) {
            self.model_updates.push(plan);
        }
        self
    }

    pub fn set_model_fields(mut self, model: &T, fields: &[String]) -> Self {
        if let Some(plan) = common_helpers::model_update_plan(model, Some(fields)) {
            self.model_updates.push(plan);
        }
        self
    }

    pub fn to_sql(&self) -> crate::Result<SqlStatement> {
        let statements = self.build_all_sql()?;
        let mut sql_statements = Vec::with_capacity(statements.len());
        for (statement, rust_types) in statements {
            sql_statements.push(
                SingleSqlStatement::new(statement.sql, statement.params)
                    .with_param_rust_types(rust_types)
                    .with_optimistic_lock(statement.versioned, statement.version_update),
            );
        }
        Ok(SqlStatement::batch(DbType::PostgreSQL, sql_statements))
    }

    /// 执行更新操作
    pub async fn execute(self) -> crate::Result<u64> {
        <Self as SqlExecutor>::execute(self).await
    }

    /// 执行更新并返回被更新的行数据（PostgreSQL RETURNING 支持）
    ///
    /// 版本化模型（乐观锁）在语句命中 0 行时返回 `optimistic_lock_conflict`
    /// 错误（与 MSSQL 口径一致），不再静默返回空集合。
    pub async fn returning(self) -> crate::Result<Vec<T>> {
        let sql = self.to_sql()?;
        let mut results = Vec::new();
        for statement in &sql.statements {
            let rust_types = statement.param_rust_types.as_deref().unwrap_or(&[]);
            let returning_sql = format!("{} RETURNING *", statement.sql);
            let returning_sql = questdb_nonce_sql(self.db_type, &returning_sql);
            let rows = pg_query_with_types(
                self.client,
                returning_sql.as_ref(),
                &statement.params,
                rust_types,
            )
            .await?;
            if statement.versioned && rows.is_empty() {
                return Err(common_helpers::optimistic_lock_conflict::<T>());
            }
            for row in rows {
                let model = pg_decode_returning_model_from_row::<T>(&row)?;
                results.push(model);
            }
        }
        Ok(results)
    }

    fn build_all_sql(&self) -> crate::Result<UpdateSqlBatch> {
        // QuestDB 明确禁止更新 designated timestamp 列，统一走公共校验
        #[cfg(feature = "questdb")]
        if self.db_type.is_questdb() {
            common_helpers::validate_questdb_update_columns::<T>(
                self.db_type,
                self.sets
                    .iter()
                    .map(|assignment| assignment.column.as_str())
                    .chain(
                        self.model_updates
                            .iter()
                            .flat_map(|plan| plan.sets.iter().map(|(column, _)| column.as_str())),
                    ),
            )?;
        }

        let mut statements = Vec::new();

        // Base UPDATE from sets/filters
        if !self.sets.is_empty() || (self.model_updates.is_empty() && !self.filters.is_empty()) {
            let mut rust_types = Vec::new();
            for assignment in &self.sets {
                pg_collect_update_assignment_param_rust_types::<T>(assignment, &mut rust_types);
            }
            for filter in &self.filters {
                pg_collect_filter_param_rust_types::<T>(filter, &mut rust_types);
            }
            let (sql, params) = common_helpers::build_update_sql_for_route::<T>(
                DbType::PostgreSQL,
                &self.table_route,
                &self.sets,
                &self.filters,
            )?;
            statements.push((
                common_helpers::ModelSqlStatement {
                    sql,
                    params,
                    versioned: false,
                    version_update: None,
                    param_columns: None,
                },
                rust_types,
            ));
        }

        if let Some(batch_statements) = common_helpers::build_bulk_model_update_statements::<T>(
            DbType::PostgreSQL,
            &self.model_updates,
        )? {
            for statement in batch_statements {
                let rust_types =
                    pg_model_statement_param_rust_types::<T>(&statement).unwrap_or_default();
                statements.push((statement, rust_types));
            }
        } else {
            for plan in &self.model_updates {
                let mut rust_types = Vec::new();
                for (col_name, value) in &plan.sets {
                    rust_types.push(
                        pg_model_column_rust_type::<T>(col_name)
                            .unwrap_or_else(|| infer_model_value_rust_type(value)),
                    );
                }
                for filter in &plan.filters {
                    pg_collect_filter_param_rust_types::<T>(filter, &mut rust_types);
                }
                statements.push((
                    common_helpers::build_model_update_sql::<T>(DbType::PostgreSQL, plan)?,
                    rust_types,
                ));
            }
        }

        Ok(statements)
    }
}

impl<'a, T: Model> SqlExecutor for UpdateExecutor<'a, T> {
    type Output = u64;

    fn to_sql(&self) -> crate::Result<SqlStatement> {
        UpdateExecutor::to_sql(self)
    }

    async fn execute_with_sql(self, sql: SqlStatement) -> crate::Result<Self::Output> {
        let mut total: u64 = 0;
        for statement in &sql.statements {
            let rust_types = statement.param_rust_types.as_deref().unwrap_or(&[]);
            let statement_sql = questdb_nonce_sql(self.db_type, &statement.sql);
            let result = pg_execute_with_types(
                self.client,
                statement_sql.as_ref(),
                &statement.params,
                rust_types,
            )
            .await?;
            if statement.versioned && result == 0 {
                return Err(common_helpers::optimistic_lock_conflict::<T>());
            }
            if result > 0 {
                if let Some(update) = &statement.version_update {
                    update.apply();
                }
            }
            total += result;
        }
        Ok(total)
    }
}

impl<'a, T: Model + 'static + Send> std::future::IntoFuture for UpdateExecutor<'a, T> {
    type Output = crate::Result<u64>;
    type IntoFuture =
        std::pin::Pin<Box<dyn std::future::Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move { self.execute().await })
    }
}

fn pg_value_to_param(value: &Value, rust_type: Option<&str>) -> PostgreSQLParam {
    match value {
        Value::Integer(value) => match rust_type {
            Some("i64" | "u64" | "usize" | "isize") => Box::new(*value),
            Some("i8" | "i16" | "i32" | "u8" | "u16" | "u32") => {
                Box::new(*value as i32)
            }
            Some(_) => Box::new(value.to_string()),
            None => {
                // 未携带列类型：按数值范围选择 i32/i64，避免大整数被静默截断
                if *value >= i32::MIN as i64 && *value <= i32::MAX as i64 {
                    Box::new(*value as i32)
                } else {
                    Box::new(*value)
                }
            }
        },
        Value::Text(value) => match rust_type {
            Some(rust_type) if is_vec_string_type(rust_type) => {
                Box::new(crate::model::parse_string_vec_text(value))
            }
            Some(_) => Box::new(PgTextParam::from(value.clone())),
            None => Box::new(value.clone()),
        },
        Value::TextArray(value) => match rust_type {
            Some(rust_type) if is_vec_string_type(rust_type) => {
                Box::new(crate::model::normalize_string_vec(value.clone()))
            }
            _ => Box::new(value.clone()),
        },
        Value::Real(value) => Box::new(*value),
        Value::Decimal(value) | Value::BigDecimal(value) => {
            Box::new(PgNumericTextParam(value.clone()))
        }
        Value::Boolean(value) => Box::new(*value),
        Value::Bytes(value) => Box::new(value.clone()),
        Value::IntegerArray(value) => Box::new(value.clone()),
        Value::BigIntArray(value) => Box::new(value.clone()),
        Value::NullableBigIntArray(value) => Box::new(value.clone()),
        Value::Duration(value) => Box::new(to_postgres_interval(*value)),
        Value::DateTime(value) => match rust_type {
            Some(_) => Box::new(PgDateTimeParam(*value)),
            None => Box::new(*value),
        },
        Value::Date(value) => Box::new(*value),
        Value::Time(value) => Box::new(*value),
        Value::Json(value) => Box::new(PgJsonParam(value.clone())),
        Value::Uuid(value) => Box::new(*value),
        Value::BigInt(value) => match i64::try_from(*value) {
            Ok(value) => Box::new(value),
            // 超出 i64 的 BIGINT 无法按整型绑定，交给 PG 以 numeric 报显式越界错误
            Err(_) => Box::new(PgNumericTextParam(value.to_string())),
        },
        Value::Null => match rust_type {
            None => Box::new(None::<i32>),
            Some(rust_type) if is_vec_i32_type(rust_type) => Box::new(None::<Vec<i32>>),
            Some(rust_type) if is_vec_i64_type(rust_type) => Box::new(None::<Vec<i64>>),
            Some(rust_type) if is_vec_option_i64_type(rust_type) => {
                Box::new(None::<Vec<Option<i64>>>)
            }
            Some(rust_type) if is_vec_string_type(rust_type) => Box::new(None::<Vec<String>>),
            Some("i64" | "u64" | "usize" | "isize") => Box::new(None::<i64>),
            Some("i32" | "i16" | "i8" | "u16" | "u32" | "u8") => Box::new(None::<i32>),
            Some("String" | "&str") => Box::new(PgMaybeTextParam(None)),
            Some("JsonValue" | "serde_json::Value") => Box::new(PgMaybeJsonParam(None)),
            Some("f32" | "f64") => Box::new(None::<f64>),
            Some("Decimal" | "rust_decimal::Decimal" | "BigDecimal" | "bigdecimal::BigDecimal") => {
                Box::new(PgMaybeNumericTextParam(None))
            }
            Some("Duration" | "std::time::Duration") => Box::new(None::<PgInterval>),
            Some("Uuid" | "uuid::Uuid") => Box::new(None::<uuid::Uuid>),
            Some("bool") => Box::new(None::<bool>),
            Some("Vec<u8>" | "std::vec::Vec<u8>" | "alloc::vec::Vec<u8>" | "&[u8]") => {
                Box::new(None::<Vec<u8>>)
            }
            Some(
                "DateTime"
                | "DateTime<Utc>"
                | "chrono::DateTime"
                | "chrono::DateTime<chrono::Utc>"
                | "NaiveDateTime"
                | "chrono::NaiveDateTime",
            ) => Box::new(PgMaybeDateTimeParam(None)),
            Some("NaiveDate" | "chrono::NaiveDate") => Box::new(None::<chrono::NaiveDate>),
            Some("NaiveTime" | "chrono::NaiveTime") => Box::new(None::<chrono::NaiveTime>),
            Some(_) => Box::new(PgMaybeTextParam(None)),
        },
    }
}

/// 将 ormer Value 转换为 tokio-postgres 参数，并按列类型选择整数和 NULL 类型。
fn values_to_params_with_types(
    values: &[Value],
    rust_types: &[&str],
) -> crate::Result<Vec<PostgreSQLParam>> {
    if rust_types.is_empty() {
        return values_to_params(values);
    }
    let mut params = Vec::with_capacity(values.len());
    for (idx, value) in values.iter().enumerate() {
        let rust_type = rust_types[idx % rust_types.len()];
        params.push(pg_value_to_param(value, Some(rust_type)));
    }
    Ok(params)
}

fn values_to_params_for_query(
    values: &[Value],
    rust_types: &[&str],
) -> crate::Result<Vec<PostgreSQLParam>> {
    if values.len() == rust_types.len() {
        values_to_params_with_types(values, rust_types)
    } else {
        values_to_params(values)
    }
}

fn values_to_params_auto_integer(values: &[Value]) -> Vec<PostgreSQLParam> {
    values
        .iter()
        .map(|value| match value {
            Value::Integer(value) if *value >= i32::MIN as i64 && *value <= i32::MAX as i64 => {
                Box::new(*value as i32) as PostgreSQLParam
            }
            Value::Integer(value) => Box::new(*value) as PostgreSQLParam,
            Value::Null => Box::new(None::<i32>) as PostgreSQLParam,
            value => pg_value_to_param(value, None),
        })
        .collect()
}

fn values_to_params_with_integer_hint(
    values: &[Value],
    rust_type: &'static str,
) -> Vec<PostgreSQLParam> {
    values
        .iter()
        .map(|value| match value {
            Value::Integer(_) | Value::Null => pg_value_to_param(value, Some(rust_type)),
            value => pg_value_to_param(value, None),
        })
        .collect()
}

/// 将 ormer Value 转换为 tokio-postgres 参数（旧版本，根据值大小选择类型）。
fn values_to_params(values: &[Value]) -> crate::Result<Vec<PostgreSQLParam>> {
    Ok(values
        .iter()
        .map(|value| pg_value_to_param(value, None))
        .collect())
}

/// Related 查询执行器（支持2表关联查询）
pub struct RelatedSelectExecutor<'a, T: Model, R: Model> {
    select: RelatedSelect<T, R>,
    client: &'a tokio_postgres::Client,
    _marker: PhantomData<(T, R)>,
}

/// SelectStream - 流式查询执行器 (PostgreSQL)
pub struct SelectStream<'a, T: Model> {
    select: Select<T>,
    conn: super::common::StreamConnection<'a>,
    _marker: std::marker::PhantomData<&'a T>,
}

impl<'a, T: Model> SelectExecutor<'a, T> {
    /// 创建流式查询执行器
    pub fn stream(self) -> SelectStream<'a, T> {
        SelectStream {
            select: self.select,
            conn: super::common::StreamConnection::PostgreSQL(self.client),
            _marker: std::marker::PhantomData,
        }
    }
}

impl<'a, T: Model + 'static> SelectStream<'a, T> {
    /// 返回异步迭代器  
    pub async fn into_iter(self) -> crate::Result<SelectStreamIterator<'a, T>> {
        let param_rust_types = self.select.param_rust_types();
        let (sql, params) = self.select.try_to_sql_with_params(DbType::PostgreSQL)?;
        let pg_params = values_to_params_for_query(&params, &param_rust_types)?;
        let param_refs = pg_param_refs(&pg_params);

        // 从 StreamConnection 获取 client 引用（变体不匹配返回错误而非 panic）
        let client = *self.conn.expect_postgresql()?;

        // 使用 query_raw 获取 RowStream
        let row_stream = client.query_raw(&sql, param_refs).trace().await?;

        Ok(SelectStreamIterator {
            _conn: self.conn,
            row_stream: Box::pin(row_stream),
            _marker: std::marker::PhantomData,
        })
    }
}

/// SelectStreamIterator - 流式查询迭代器 (PostgreSQL)
pub struct SelectStreamIterator<'a, T: Model> {
    _conn: super::common::StreamConnection<'a>,
    row_stream: std::pin::Pin<Box<tokio_postgres::RowStream>>,
    _marker: std::marker::PhantomData<&'a T>,
}

impl<'a, T: Model + 'static> SelectStreamIterator<'a, T> {
    /// 获取下一行数据
    pub async fn next(&mut self) -> Option<crate::Result<T>> {
        use futures::StreamExt;

        match self.row_stream.next().await {
            Some(Ok(row)) => {
                // 解析行数据为 Model
                let mut data = HashMap::new();
                for (i, col_name) in T::COLUMNS.iter().enumerate() {
                    let ormer_value = match pg_model_value_from_row::<T>(&row, i, i) {
                        Ok(value) => value,
                        Err(err) => {
                            return Some(Err(err.context(format!("column '{}'", col_name))));
                        }
                    };

                    data.insert(col_name.to_string(), ormer_value);
                }
                let ormer_row = crate::model::Row::new(data);
                Some(T::from_row(&ormer_row))
            }
            Some(Err(e)) => Some(Err(crate::ormer_error!(
                "tokio_postgres::RowStream::next failed: {e}"
            ))),
            None => None,
        }
    }
}

impl_backend_related_executor_methods_with_lifetime!(
    RelatedSelectExecutor,
    client,
    &'a tokio_postgres::Client,
    RelatedSelect
);

impl<'a, T: Model, R: Model> RelatedSelectExecutor<'a, T, R> {
    pub async fn collect<C: FromIterator<T>>(self) -> crate::Result<C> {
        let results = self.collect_inner().trace().await?;
        Ok(results.into_iter().collect())
    }

    pub(crate) fn into_collect_future(self) -> RelatedCollectFuture<'a, T, R> {
        RelatedCollectFuture { executor: self }
    }

    async fn collect_inner(self) -> crate::Result<Vec<T>> {
        let param_rust_types = self.select.param_rust_types();
        let (sql, params) = self.select.try_to_sql_with_params(DbType::PostgreSQL)?;
        let rows = pg_query_for_query(self.client, &sql, &params, &param_rust_types).await?;

        let mut results = Vec::new();
        for row in rows {
            let model = pg_decode_model_from_row::<T>(&row)?;
            results.push(model);
        }
        Ok(results)
    }
}

pub struct RelatedCollectFuture<'a, T: Model, R: Model> {
    executor: RelatedSelectExecutor<'a, T, R>,
}

impl<'a, T: Model + 'static + Send, R: Model + 'static + Send> std::future::IntoFuture
    for RelatedCollectFuture<'a, T, R>
{
    type Output = crate::Result<Vec<T>>;
    type IntoFuture =
        std::pin::Pin<Box<dyn std::future::Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move { self.executor.collect_inner().await })
    }
}

/// MultiTable 查询执行器（支持3表关联查询）
pub struct MultiTableSelectExecutor<'a, T: Model, R1: Model, R2: Model> {
    select: MultiTableSelect<T, R1, R2>,
    client: &'a tokio_postgres::Client,
    _marker: PhantomData<(T, R1, R2)>,
}

impl_backend_multi_table_executor_methods_with_lifetime!(
    MultiTableSelectExecutor,
    client,
    &'a tokio_postgres::Client,
    MultiTableSelect
);

impl<'a, T: Model, R1: Model, R2: Model> MultiTableSelectExecutor<'a, T, R1, R2> {
    /// 多表查询的主表行收集入口（L18）：统一层 collect() 经此取回行数据，
    /// 实现复用既有 collect_inner。
    pub(crate) async fn collect_rows(self) -> crate::Result<Vec<T>> {
        self.collect_inner().await
    }

    async fn collect_inner(self) -> crate::Result<Vec<T>> {
        let param_rust_types = self.select.param_rust_types();
        let (sql, params) = self.select.try_to_sql_with_params(DbType::PostgreSQL)?;
        let rows = pg_query_for_query(self.client, &sql, &params, &param_rust_types).await?;

        let mut results = Vec::new();
        for row in rows {
            let model = pg_decode_model_from_row::<T>(&row)?;
            results.push(model);
        }
        Ok(results)
    }
}

pub struct MultiTableCollectFuture<'a, T: Model, R1: Model, R2: Model> {
    executor: MultiTableSelectExecutor<'a, T, R1, R2>,
}
/// 关联/多表查询的同谓词行数统计：`SELECT COUNT(*) FROM (<原子查询>)`。
macro_rules! impl_related_count_pg {
    ($executor:ident, [$($g:tt)*], [$($ty:tt)*]) => {
        impl<$($g)*> $executor<$($ty)*> {
            /// 统计同谓词总行数（列表分页 total_count 用）。
            pub async fn count(self) -> crate::Result<i64> {
                let param_rust_types = self.select.param_rust_types();
                let (sql, params) = self.select.to_count_sql_with_params(DbType::PostgreSQL);
                let rows = pg_query_for_query(
                    self.client,
                    &sql,
                    &params,
                    &param_rust_types,
                )
                .await?;
                if let Some(row) = rows.first() {
                    Ok(row.try_get::<_, i64>(0)?)
                } else {
                    Ok(0)
                }
            }
        }
    };
}
impl_related_count_pg!(RelatedSelectExecutor, ['a, T: Model, R: Model], ['a, T, R]);
impl_related_count_pg!(
    MultiTableSelectExecutor,
    ['a, T: Model, R1: Model, R2: Model],
    ['a, T, R1, R2]
);
impl_related_count_pg!(
    FourTableSelectExecutor,
    ['a, T: Model, R1: Model, R2: Model, R3: Model],
    ['a, T, R1, R2, R3]
);


impl<'a, T: Model + 'static + Send, R1: Model + 'static + Send, R2: Model + 'static + Send>
    std::future::IntoFuture for MultiTableCollectFuture<'a, T, R1, R2>
{
    type Output = crate::Result<Vec<T>>;
    type IntoFuture =
        std::pin::Pin<Box<dyn std::future::Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move { self.executor.collect_inner().await })
    }
}

/// FourTable 查询执行器（支持4表关联查询）
pub struct FourTableSelectExecutor<'a, T: Model, R1: Model, R2: Model, R3: Model> {
    select: FourTableSelect<T, R1, R2, R3>,
    client: &'a tokio_postgres::Client,
    _marker: PhantomData<(T, R1, R2, R3)>,
}

impl_backend_four_table_executor_methods_with_lifetime!(
    FourTableSelectExecutor,
    client,
    &'a tokio_postgres::Client,
    FourTableSelect
);

impl<'a, T: Model, R1: Model, R2: Model, R3: Model> FourTableSelectExecutor<'a, T, R1, R2, R3> {
    /// 多表查询的主表行收集入口（L18）：统一层 collect() 经此取回行数据，
    /// 实现复用既有 collect_inner。
    pub(crate) async fn collect_rows(self) -> crate::Result<Vec<T>> {
        self.collect_inner().await
    }

    async fn collect_inner(self) -> crate::Result<Vec<T>> {
        let param_rust_types = self.select.param_rust_types();
        let (sql, params) = self.select.try_to_sql_with_params(DbType::PostgreSQL)?;
        let rows = pg_query_for_query(self.client, &sql, &params, &param_rust_types).await?;

        let mut results = Vec::new();
        for row in rows {
            let model = pg_decode_model_from_row::<T>(&row)?;
            results.push(model);
        }
        Ok(results)
    }
}

pub struct FourTableCollectFuture<'a, T: Model, R1: Model, R2: Model, R3: Model> {
    executor: FourTableSelectExecutor<'a, T, R1, R2, R3>,
}

impl<
    'a,
    T: Model + 'static + Send,
    R1: Model + 'static + Send,
    R2: Model + 'static + Send,
    R3: Model + 'static + Send,
> std::future::IntoFuture for FourTableCollectFuture<'a, T, R1, R2, R3>
{
    type Output = crate::Result<Vec<T>>;
    type IntoFuture =
        std::pin::Pin<Box<dyn std::future::Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move { self.executor.collect_inner().await })
    }
}

impl_backend_join_executor_methods_with_lifetime!(
    LeftJoinedSelectExecutor,
    client,
    &'a tokio_postgres::Client,
    LeftJoinedSelect
);
impl_backend_join_executor_methods_with_lifetime!(
    InnerJoinedSelectExecutor,
    client,
    &'a tokio_postgres::Client,
    InnerJoinedSelect
);
impl_backend_join_executor_methods_with_lifetime!(
    RightJoinedSelectExecutor,
    client,
    &'a tokio_postgres::Client,
    RightJoinedSelect
);

/// LeftJoinedSelectExecutor 实现
impl<'a, T: Model, J: Model> LeftJoinedSelectExecutor<'a, T, J> {
    /// 克隆executor（保持相同的client引用）
    pub fn clone_with_client(&self) -> Self {
        Self {
            select: self.select.clone(),
            client: self.client,
            _marker: PhantomData,
        }
    }

    pub fn collect<C: FromIterator<(T, Option<J>)> + 'static>(
        &self,
    ) -> LeftJoinCollectFuture<'a, T, J> {
        LeftJoinCollectFuture {
            executor: self.clone_with_client(),
            _marker: PhantomData,
        }
    }
}

/// LEFT JOIN Collect future
pub struct LeftJoinCollectFuture<'a, T: Model, J: Model> {
    executor: LeftJoinedSelectExecutor<'a, T, J>,
    _marker: PhantomData<(T, J)>,
}

impl<'a, T: Model + 'static + Send, J: Model + 'static + Send> std::future::IntoFuture
    for LeftJoinCollectFuture<'a, T, J>
{
    type Output = crate::Result<Vec<(T, Option<J>)>>;
    type IntoFuture =
        std::pin::Pin<Box<dyn std::future::Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move { self.executor.collect_inner().await })
    }
}

impl<'a, T: Model, J: Model> LeftJoinedSelectExecutor<'a, T, J> {
    async fn collect_inner<C: FromIterator<(T, Option<J>)>>(self) -> crate::Result<C> {
        let param_rust_types = self.select.param_rust_types();
        let (sql, params) = self.select.to_sql_with_params(DbType::PostgreSQL);
        let rows = pg_query_for_query(self.client, &sql, &params, &param_rust_types).await?;

        let mut results = Vec::new();
        let t_col_count = T::COLUMNS.len();

        for row in rows {
            let mut t_data = HashMap::new();
            for (i, col_name) in T::COLUMNS.iter().enumerate() {
                let ormer_value = pg_model_value_from_row::<T>(&row, i, i)?;
                t_data.insert(col_name.to_string(), ormer_value);
            }
            let t_model = T::from_row(&Row::new(t_data))?;

            // 尝试读取 J 的列
            let mut j_data = HashMap::new();
            let mut j_is_null = true;
            for (i, col_name) in J::COLUMNS.iter().enumerate() {
                let idx = t_col_count + i;
                let ormer_value = pg_outer_join_model_value_from_row::<J>(&row, i, idx)?;
                if !matches!(ormer_value, crate::model::Value::Null) {
                    j_is_null = false;
                }
                j_data.insert(col_name.to_string(), ormer_value);
            }

            if j_is_null {
                results.push((t_model, None));
            } else {
                let j_model = J::from_row(&Row::new(j_data))?;
                results.push((t_model, Some(j_model)));
            }
        }

        Ok(results.into_iter().collect())
    }
}

/// InnerJoinedSelectExecutor 实现
impl<'a, T: Model, J: Model> InnerJoinedSelectExecutor<'a, T, J> {
    /// 克隆executor（保持相同的client引用）
    pub fn clone_with_client(&self) -> Self {
        Self {
            select: self.select.clone(),
            client: self.client,
            _marker: PhantomData,
        }
    }

    pub fn collect<C: FromIterator<(T, J)> + 'static>(&self) -> InnerJoinCollectFuture<'a, T, J> {
        InnerJoinCollectFuture {
            executor: self.clone_with_client(),
            _marker: PhantomData,
        }
    }
}

/// INNER JOIN Collect future
pub struct InnerJoinCollectFuture<'a, T: Model, J: Model> {
    executor: InnerJoinedSelectExecutor<'a, T, J>,
    _marker: PhantomData<(T, J)>,
}

impl<'a, T: Model + 'static + Send, J: Model + 'static + Send> std::future::IntoFuture
    for InnerJoinCollectFuture<'a, T, J>
{
    type Output = crate::Result<Vec<(T, J)>>;
    type IntoFuture =
        std::pin::Pin<Box<dyn std::future::Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move { self.executor.collect_inner().await })
    }
}

impl<'a, T: Model, J: Model> InnerJoinedSelectExecutor<'a, T, J> {
    async fn collect_inner<C: FromIterator<(T, J)>>(self) -> crate::Result<C> {
        let param_rust_types = self.select.param_rust_types();
        let (sql, params) = self.select.to_sql_with_params(DbType::PostgreSQL);
        let rows = pg_query_for_query(self.client, &sql, &params, &param_rust_types).await?;

        let mut results = Vec::new();
        let t_col_count = T::COLUMNS.len();

        for row in rows {
            let mut t_data = HashMap::new();
            for (i, col_name) in T::COLUMNS.iter().enumerate() {
                let ormer_value = pg_model_value_from_row::<T>(&row, i, i)?;
                t_data.insert(col_name.to_string(), ormer_value);
            }
            let t_model = T::from_row(&Row::new(t_data))?;

            let mut j_data = HashMap::new();
            for (i, col_name) in J::COLUMNS.iter().enumerate() {
                let idx = t_col_count + i;
                let ormer_value = pg_model_value_from_row::<J>(&row, i, idx)?;
                j_data.insert(col_name.to_string(), ormer_value);
            }

            let j_model = J::from_row(&Row::new(j_data))?;
            results.push((t_model, j_model));
        }

        Ok(results.into_iter().collect())
    }
}

/// RightJoinedSelectExecutor 实现
impl<'a, T: Model, J: Model> RightJoinedSelectExecutor<'a, T, J> {
    /// 克隆executor（保持相同的client引用）
    pub fn clone_with_client(&self) -> Self {
        Self {
            select: self.select.clone(),
            client: self.client,
            _marker: PhantomData,
        }
    }

    pub fn collect<C: FromIterator<(Option<T>, J)> + 'static>(
        &self,
    ) -> RightJoinCollectFuture<'a, T, J> {
        RightJoinCollectFuture {
            executor: self.clone_with_client(),
            _marker: PhantomData,
        }
    }
}

/// RIGHT JOIN Collect future
pub struct RightJoinCollectFuture<'a, T: Model, J: Model> {
    executor: RightJoinedSelectExecutor<'a, T, J>,
    _marker: PhantomData<(T, J)>,
}

impl<'a, T: Model + 'static + Send, J: Model + 'static + Send> std::future::IntoFuture
    for RightJoinCollectFuture<'a, T, J>
{
    type Output = crate::Result<Vec<(Option<T>, J)>>;
    type IntoFuture =
        std::pin::Pin<Box<dyn std::future::Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move { self.executor.collect_inner().await })
    }
}

impl<'a, T: Model, J: Model> RightJoinedSelectExecutor<'a, T, J> {
    async fn collect_inner<C: FromIterator<(Option<T>, J)>>(self) -> crate::Result<C> {
        let param_rust_types = self.select.param_rust_types();
        let (sql, params) = self.select.to_sql_with_params(DbType::PostgreSQL);
        let rows = pg_query_for_query(self.client, &sql, &params, &param_rust_types).await?;

        let mut results = Vec::new();
        let t_col_count = T::COLUMNS.len();

        for row in rows {
            let mut t_data = HashMap::new();
            let mut t_is_null = true;
            for (i, col_name) in T::COLUMNS.iter().enumerate() {
                let ormer_value = pg_outer_join_model_value_from_row::<T>(&row, i, i)?;
                if !matches!(ormer_value, crate::model::Value::Null) {
                    t_is_null = false;
                }
                t_data.insert(col_name.to_string(), ormer_value);
            }

            let t_model = if t_is_null {
                None
            } else {
                Some(T::from_row(&Row::new(t_data))?)
            };

            let mut j_data = HashMap::new();
            for (i, col_name) in J::COLUMNS.iter().enumerate() {
                let idx = t_col_count + i;
                let ormer_value = pg_model_value_from_row::<J>(&row, i, idx)?;
                j_data.insert(col_name.to_string(), ormer_value);
            }

            let j_model = J::from_row(&Row::new(j_data))?;
            results.push((t_model, j_model));
        }

        Ok(results.into_iter().collect())
    }
}

/// 将 PostgreSQL 行中的值转换为 ormer Value
fn convert_postgres_value(
    row: &tokio_postgres::Row,
    index: usize,
) -> crate::Result<crate::model::Value> {
    use tokio_postgres::types::Type;

    let col_type = row.columns()[index].type_();

    if matches!(col_type.kind(), postgres_types::Kind::Enum(_)) {
        if let Ok(v) = row.try_get::<_, Option<PgEnumText>>(index) {
            return Ok(match v {
                Some(val) => crate::model::Value::Text(val.0),
                None => crate::model::Value::Null,
            });
        }
    }

    match col_type.name() {
        "_int4" => {
            if let Ok(v) = row.try_get::<_, Option<Vec<i32>>>(index) {
                return Ok(match v {
                    Some(val) => crate::model::Value::IntegerArray(val),
                    None => crate::model::Value::Null,
                });
            }
        }
        "_int8" => {
            if let Ok(v) = row.try_get::<_, Option<Vec<Option<i64>>>>(index) {
                return Ok(match v {
                    Some(val) => crate::model::Value::NullableBigIntArray(val),
                    None => crate::model::Value::Null,
                });
            }
        }
        _ => {}
    }

    if let Ok(v) = row.try_get::<_, Option<Vec<String>>>(index) {
        return Ok(match v {
            Some(val) => crate::model::Value::TextArray(val),
            None => crate::model::Value::Null,
        });
    }

    // 根据PostgreSQL类型选择正确的Rust类型
    match *col_type {
        // 整数类型 - 需要根据实际大小选择
        Type::INT2 => {
            if let Ok(v) = row.try_get::<_, Option<i16>>(index) {
                return Ok(match v {
                    Some(val) => crate::model::Value::Integer(val as i64),
                    None => crate::model::Value::Null,
                });
            }
        }
        Type::INT4 => {
            if let Ok(v) = row.try_get::<_, Option<i32>>(index) {
                return Ok(match v {
                    Some(val) => crate::model::Value::Integer(val as i64),
                    None => crate::model::Value::Null,
                });
            }
        }
        Type::INT8 => {
            if let Ok(v) = row.try_get::<_, Option<i64>>(index) {
                return Ok(match v {
                    Some(val) => crate::model::Value::Integer(val),
                    None => crate::model::Value::Null,
                });
            }
        }
        Type::UUID => {
            if let Ok(v) = row.try_get::<_, Option<uuid::Uuid>>(index) {
                return Ok(match v {
                    Some(val) => crate::model::Value::Uuid(val),
                    None => crate::model::Value::Null,
                });
            }
        }
        // 文本类型
        Type::TEXT | Type::VARCHAR | Type::CHAR | Type::BPCHAR | Type::NAME => {
            if let Ok(v) = row.try_get::<_, Option<String>>(index) {
                return Ok(match v {
                    Some(val) => crate::model::Value::Text(val),
                    None => crate::model::Value::Null,
                });
            }
        }
        // 浮点类型
        Type::FLOAT4 => {
            if let Ok(v) = row.try_get::<_, Option<f32>>(index) {
                return Ok(match v {
                    Some(val) => crate::model::Value::Real(val as f64),
                    None => crate::model::Value::Null,
                });
            }
        }
        Type::FLOAT8 => {
            if let Ok(v) = row.try_get::<_, Option<f64>>(index) {
                return Ok(match v {
                    Some(val) => crate::model::Value::Real(val),
                    None => crate::model::Value::Null,
                });
            }
        }
        Type::NUMERIC => {
            if let Ok(v) = row.try_get::<_, Option<PgNumericText>>(index) {
                return Ok(match v {
                    Some(val) => crate::model::Value::BigDecimal(val.0),
                    None => crate::model::Value::Null,
                });
            }
        }
        // 布尔类型
        Type::BOOL => {
            if let Ok(v) = row.try_get::<_, Option<bool>>(index) {
                return Ok(match v {
                    Some(true) => crate::model::Value::Integer(1),
                    Some(false) => crate::model::Value::Integer(0),
                    None => crate::model::Value::Null,
                });
            }
        }
        // 字节类型
        Type::BYTEA => {
            if let Ok(v) = row.try_get::<_, Option<Vec<u8>>>(index) {
                return Ok(match v {
                    Some(val) => crate::model::Value::Bytes(val),
                    None => crate::model::Value::Null,
                });
            }
        }
        // 日期时间类型
        Type::TIMESTAMP => {
            if let Ok(v) = row.try_get::<_, Option<chrono::NaiveDateTime>>(index) {
                return Ok(match v {
                    Some(val) => {
                        let utc = chrono::DateTime::from_naive_utc_and_offset(val, chrono::Utc);
                        crate::model::Value::DateTime(utc)
                    }
                    None => crate::model::Value::Null,
                });
            }
        }
        Type::TIMESTAMPTZ => {
            if let Ok(v) = row.try_get::<_, Option<chrono::DateTime<chrono::Utc>>>(index) {
                return Ok(match v {
                    Some(val) => crate::model::Value::DateTime(val),
                    None => crate::model::Value::Null,
                });
            }
        }
        Type::DATE => {
            if let Ok(v) = row.try_get::<_, Option<chrono::NaiveDate>>(index) {
                return Ok(match v {
                    Some(val) => crate::model::Value::Date(val),
                    None => crate::model::Value::Null,
                });
            }
        }
        Type::TIME => {
            if let Ok(v) = row.try_get::<_, Option<chrono::NaiveTime>>(index) {
                return Ok(match v {
                    Some(val) => crate::model::Value::Time(val),
                    None => crate::model::Value::Null,
                });
            }
        }
        // INTERVAL 列解码为 Duration（与主 SELECT 路径 pg_value_from_row_cell 一致）
        Type::INTERVAL => {
            if let Ok(v) = row.try_get::<_, Option<PgInterval>>(index) {
                return Ok(match v {
                    Some(val) => {
                        crate::model::Value::Duration(from_postgres_interval(val))
                    }
                    None => crate::model::Value::Null,
                });
            }
        }
        Type::JSON | Type::JSONB => {
            if let Ok(v) = row.try_get::<_, Option<PgJsonText>>(index) {
                return Ok(match v {
                    Some(val) => crate::model::Value::Json(val.0),
                    None => crate::model::Value::Null,
                });
            }
        }
        _ => {}
    }

    Err(crate::ormer_error!(format!(
        "Unsupported column type {:?} at index {}",
        col_type, index
    )))
}


#[cfg(test)]
mod block_delete_tests {
    use super::*;
    use crate::abstract_layer::common::common_helpers::AlignedBlockRange;
    use crate::model::ColumnSchema;

    struct TsEvent;

    fn ts_column(name: &'static str, hypertable: Option<std::time::Duration>) -> ColumnSchema {
        ColumnSchema {
            rust_name: name,
            name,
            rust_type: "DateTime<Utc>",
            hypertable,
            ..unused_fields(name)
        }
    }

    // ColumnSchema 无 Default；测试只需 name/rust_type/hypertable 三个字段
    pub(super) fn unused_fields(name: &'static str) -> ColumnSchema {
        ColumnSchema {
            rust_name: name,
            name,
            rust_type: "",
            is_primary: false,
            is_auto_increment: false,
            is_nullable: false,
            unique_group: None,
            unique_name: None,
            is_indexed: false,
            index_group: None,
            index_name: None,
            index_order: None,
            index_where: None,
            foreign_key: None,
            enum_variants: None,
            data_type: None,
            db_value_type: None,
            default: None,
            check: None,
            hypertable: None,
            hypertable_space: None,
            columnstore: None,
            compress: false,
            compression: None,
            index_method: None,
            index_expression: None,
            index_columns: None,
            extra_index_decls: &[],
            old_name: None,
        }
    }

    impl Model for TsEvent {
        const TABLE_NAME: &'static str = "block_delete_events";
        const COLUMNS: &'static [&'static str] = &["id", "time"];
        const COLUMN_SCHEMA: &'static [ColumnSchema] = &[];

        type AutoIncrementKeyType = ();
        type QueryBuilder = ();
        type Where = ();
        type Update = ();

        fn column_schema() -> Vec<ColumnSchema> {
            let mut id = unused_fields("id");
            id.rust_type = "i64";
            id.is_primary = true;
            vec![
                id,
                ts_column("time", Some(std::time::Duration::from_secs(86_400))),
            ]
        }

        fn query() -> Self::QueryBuilder {}
        fn select() -> Self::QueryBuilder {}
        fn from_row(_row: &Row) -> crate::Result<Self> {
            unreachable!()
        }
        fn from_row_values(_values: &[Value]) -> crate::Result<Self> {
            unreachable!()
        }
        fn field_values(&self) -> Vec<Value> {
            Vec::new()
        }
        fn primary_key_columns() -> &'static [&'static str] {
            &["id"]
        }
        fn primary_key_values(&self) -> Vec<Value> {
            Vec::new()
        }
    }

    fn day(text: &str) -> chrono::DateTime<chrono::Utc> {
        use chrono::TimeZone;
        let naive = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").unwrap();
        chrono::Utc.from_utc_datetime(&naive)
    }

    #[cfg(feature = "questdb")]
    #[test]
    fn questdb_update_rejects_designated_timestamp_column() {
        // designated timestamp 列（此处为 "time"）禁止 UPDATE
        let error = common_helpers::validate_questdb_update_columns::<TsEvent>(
            DbType::QuestDB,
            ["time"],
        )
        .unwrap_err();
        assert!(matches!(
            error,
            crate::OrmerError::UnsupportedFeature { .. }
        ));

        // 普通列更新不受影响；非 QuestDB 后端直接放行
        common_helpers::validate_questdb_update_columns::<TsEvent>(DbType::QuestDB, ["id"])
            .unwrap();
        common_helpers::validate_questdb_update_columns::<TsEvent>(
            DbType::PostgreSQL,
            ["time"],
        )
        .unwrap();
    }

    #[cfg(feature = "questdb")]
    #[test]
    fn questdb_block_delete_generates_partition_predicate() {
        let key = common_helpers::resolve_block_key::<TsEvent>(DbType::QuestDB).unwrap();
        let range = AlignedBlockRange {
            start: None,
            end: day("2024-01-17 00:00:00"),
        };
        let sql = block_delete_questdb_sql::<TsEvent>(&key, &range)
            .unwrap()
            .statements
            .remove(0);
        assert_eq!(
            sql.sql,
            "ALTER TABLE block_delete_events DROP PARTITION WHERE time < '2024-01-17T00:00:00.000000Z'"
        );
        assert!(sql.params.is_empty());

        let range = AlignedBlockRange {
            start: Some(day("2024-01-15 00:00:00")),
            end: day("2024-01-17 00:00:00"),
        };
        let sql = block_delete_questdb_sql::<TsEvent>(&key, &range)
            .unwrap()
            .statements
            .remove(0);
        assert_eq!(
            sql.sql,
            "ALTER TABLE block_delete_events DROP PARTITION WHERE time >= '2024-01-15T00:00:00.000000Z' AND time < '2024-01-17T00:00:00.000000Z'"
        );
    }

    #[test]
    fn drop_chunks_statement_uses_named_arguments() {
        let range = AlignedBlockRange {
            start: None,
            end: day("2024-01-17 00:00:00"),
        };
        let sql = block_delete_drop_chunks_sql::<TsEvent>(&range, &crate::model::TableRoute::new())
            .unwrap()
            .statements
            .remove(0);
        assert_eq!(
            sql.sql,
            "SELECT drop_chunks(relation => 'block_delete_events'::regclass, older_than => $1::timestamptz)"
        );
        assert_eq!(sql.params.len(), 1);

        let range = AlignedBlockRange {
            start: Some(day("2024-01-15 00:00:00")),
            end: day("2024-01-17 00:00:00"),
        };
        let sql = block_delete_drop_chunks_sql::<TsEvent>(&range, &crate::model::TableRoute::new())
            .unwrap()
            .statements
            .remove(0);
        assert_eq!(
            sql.sql,
            "SELECT drop_chunks(relation => 'block_delete_events'::regclass, older_than => $1::timestamptz, newer_than => $2::timestamptz)"
        );
        // older_than 是 $1，newer_than 是 $2
        assert_eq!(sql.params.len(), 2);
    }

    #[test]
    fn fallback_statement_carries_aligned_bounds_and_annotation() {
        let key = common_helpers::resolve_block_key::<TsEvent>(DbType::PostgreSQL).unwrap();
        let range = AlignedBlockRange {
            start: None,
            end: day("2024-01-17 00:00:00"),
        };
        let sql = block_delete_fallback_sql::<TsEvent>(DbType::PostgreSQL, &key, &range, &crate::model::TableRoute::new())
            .unwrap()
            .statements
            .remove(0);
        assert_eq!(
            sql.sql,
            "/* block_delete_fallback */ DELETE FROM block_delete_events WHERE time < $1"
        );
        assert_eq!(sql.params.len(), 1);
        assert!(matches!(
            sql.params[0],
            Value::DateTime(t) if t == day("2024-01-17 00:00:00")
        ));
    }
}

/// 路由子表列存压缩 DDL 渲染测试（不依赖真实 PG）。
#[cfg(test)]
mod route_columnstore_tests {
    use super::*;
    use crate::model::ColumnSchema;

    fn column(
        name: &'static str,
        primary: bool,
        hypertable: Option<std::time::Duration>,
    ) -> ColumnSchema {
        ColumnSchema {
            rust_name: name,
            name,
            rust_type: "",
            is_primary: primary,
            hypertable,
            ..block_delete_tests::unused_fields(name)
        }
    }

    macro_rules! columnstore_test_model {
        ($model:ident, $table:literal, $route:expr, [$($col:expr),+ $(,)?]) => {
            struct $model;
            impl crate::model::Model for $model {
                const TABLE_NAME: &'static str = $table;
                const COLUMNS: &'static [&'static str] = &[];
                const COLUMN_SCHEMA: &'static [ColumnSchema] = &[];

                type AutoIncrementKeyType = ();
                type QueryBuilder = ();
                type Where = ();
                type Update = ();

                fn column_schema() -> Vec<ColumnSchema> {
                    vec![$($col),+]
                }

                fn hypertable_route_key() -> Option<&'static str> {
                    $route
                }

                fn query() -> Self::QueryBuilder {}
                fn select() -> Self::QueryBuilder {}
                fn from_row(_row: &Row) -> crate::Result<Self> {
                    unreachable!()
                }
                fn from_row_values(_values: &[Value]) -> crate::Result<Self> {
                    unreachable!()
                }
                fn field_values(&self) -> Vec<Value> {
                    Vec::new()
                }
                fn primary_key_columns() -> &'static [&'static str] {
                    &[]
                }
                fn primary_key_values(&self) -> Vec<Value> {
                    Vec::new()
                }
            }
        };
    }

    const DAY: std::time::Duration = std::time::Duration::from_secs(86_400);

    // 路由列在主键内：segmentby 取路由列
    columnstore_test_model!(
        RoutedPkModel,
        "routed_pk_events",
        Some("station"),
        [
            column("time", true, Some(DAY)),
            column("station", true, None),
            column("val", false, None),
        ]
    );

    // 路由列不在主键内：segmentby 置空（唯一索引约束禁止取路由列）
    columnstore_test_model!(
        RoutedNoPkModel,
        "routed_no_pk_events",
        Some("station"),
        [
            column("id", true, None),
            column("time", false, Some(DAY)),
            column("station", false, None),
        ]
    );

    // 只有路由键、无 #[hypertable] 时间列：普通表，无列存能力
    columnstore_test_model!(
        RouteOnlyModel,
        "route_only_events",
        Some("station"),
        [column("id", true, None), column("station", false, None)]
    );

    #[test]
    fn segmentby_uses_route_key_when_route_in_primary() {
        let sql = hypertable_columnstore_sql::<RoutedPkModel>(DbType::PostgreSQL, "routed_pk_events_val")
            .expect("routed hypertable child must generate columnstore ddl");
        assert!(sql.contains("timescaledb.columnstore = TRUE"));
        assert!(sql.contains("timescaledb.segmentby = 'station'"));
        assert!(sql.contains("timescaledb.orderby = 'time DESC'"));
        assert!(sql.contains("CALL add_columnstore_policy('public.routed_pk_events_val', after => INTERVAL '1 day', if_not_exists => TRUE)"));
        // 旧版 TimescaleDB 降级路径
        assert!(sql.contains("timescaledb.compress = TRUE"));
        assert!(sql.contains("timescaledb.compress_segmentby = 'station'"));
        assert!(sql.contains("SELECT add_compression_policy('public.routed_pk_events_val', compress_after => INTERVAL '1 day', if_not_exists => TRUE)"));
        // 幂等跳过检查 + 短锁等待（2026-11-17 jxgc 长事务锁修复）：稳态启动
        // 不再无条件 ALTER 取 ACCESS EXCLUSIVE；orderby 方向词剥离后按列名比对
        assert!(sql.contains("PERFORM set_config('lock_timeout', '2s', true)"));
        assert!(sql.contains("timescaledb_information.compression_settings"));
        assert!(sql.contains(
            "IF v_enabled AND v_seg = ARRAY['station']::name[] AND v_ord = ARRAY['time']::name[] THEN"
        ));
    }

    #[test]
    fn segmentby_empty_when_route_not_in_primary() {
        let sql = hypertable_columnstore_sql::<RoutedNoPkModel>(
            DbType::PostgreSQL,
            "routed_no_pk_events_val",
        )
        .expect("routed hypertable child must generate columnstore ddl");
        assert!(sql.contains("timescaledb.segmentby = ''"));
        assert!(!sql.contains("compress_segmentby"));
    }

    #[test]
    fn schema_qualified_table_is_rendered_and_quoted() {
        let sql = hypertable_columnstore_sql::<RoutedPkModel>(
            DbType::PostgreSQL,
            "ticket.routed_pk_events_val",
        )
        .expect("routed hypertable child must generate columnstore ddl");
        // 小写标识符无需引号，quote_identifier 原样输出
        assert!(sql.contains("ALTER TABLE ticket.routed_pk_events_val SET"));
        assert!(sql.contains("add_columnstore_policy('ticket.routed_pk_events_val',"));
    }

    #[test]
    fn route_only_model_without_hypertable_is_skipped() {
        assert!(hypertable_columnstore_sql::<RouteOnlyModel>(
            DbType::PostgreSQL,
            "route_only_events_val"
        )
        .is_none());
    }

    // DbType 变体随 feature 门控：仅在存在非 PG 类型可引用时验证跳过逻辑
    #[test]
    #[cfg(feature = "sqlite")]
    fn non_postgresql_backend_is_skipped() {
        assert!(
            hypertable_columnstore_sql::<RoutedPkModel>(DbType::Sqlite, "routed_pk_events_val")
                .is_none()
        );
    }
}
