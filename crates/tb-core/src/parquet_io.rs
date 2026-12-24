//! `results.parquet` reader and writer: one ZSTD-compressed row per trial.
//!
//! Every scalar on [`TrialRecord`] is a typed column. The nested reward is stored twice: `reward`
//! and `passed` as typed nullable columns for Polars/DuckDB queries, and `reward_json` as the full
//! record so gates and metrics survive a round trip.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, ensure};
use arrow_array::builder::StringBuilder;
use arrow_array::cast::AsArray;
use arrow_array::types::{Float64Type, Int32Type, UInt32Type, UInt64Type};
use arrow_array::{
    Array, ArrayRef, ArrowPrimitiveType, BooleanArray, Float64Array, Int32Array, PrimitiveArray,
    RecordBatch, StringArray, UInt32Array, UInt64Array,
};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use parquet::arrow::ArrowSchemaConverter;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::arrow_writer::{
    ArrowColumnChunk, ArrowColumnWriter, ArrowRowGroupWriterFactory, compute_leaves,
};
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::properties::{EnabledStatistics, WriterProperties};
use parquet::file::writer::SerializedFileWriter;
use parquet::schema::types::ColumnPath;
use rayon::prelude::*;

use crate::run::{RewardRecord, TrialRecord, TrialStatus};

const ROW_GROUP_ROWS: usize = 128 * 1024;
/// Rows converted to Arrow at a time. Bounds scratch memory and keeps long `error` strings well
/// clear of the 2 GiB limit on a single Utf8 array.
const BATCH_ROWS: usize = 8 * 1024;

/// How to extract one column from a record.
enum Column {
    Str(fn(&TrialRecord) -> &str),
    OptStr(fn(&TrialRecord) -> Option<&str>),
    U32(fn(&TrialRecord) -> u32),
    U64(fn(&TrialRecord) -> u64),
    F64(fn(&TrialRecord) -> f64),
    OptI32(fn(&TrialRecord) -> Option<i32>),
    OptF64(fn(&TrialRecord) -> Option<f64>),
    OptBool(fn(&TrialRecord) -> Option<bool>),
    RewardJson,
}

const COLUMNS: &[(&str, Column)] = &[
    ("trial_id", Column::Str(|r| &r.trial_id)),
    ("run_id", Column::Str(|r| &r.run_id)),
    ("task_id", Column::Str(|r| &r.task_id)),
    ("model", Column::Str(|r| &r.model)),
    ("harness", Column::Str(|r| &r.harness)),
    ("mod_name", Column::Str(|r| &r.mod_name)),
    ("mod_digest", Column::Str(|r| &r.mod_digest)),
    ("engine_kind", Column::Str(|r| &r.engine_kind)),
    ("attempt", Column::U32(|r| r.attempt)),
    ("status", Column::Str(|r| r.status.as_str())),
    (
        "reward",
        Column::OptF64(|r| Some(r.reward.as_ref()?.reward)),
    ),
    (
        "passed",
        Column::OptBool(|r| Some(r.reward.as_ref()?.passed)),
    ),
    ("cost_usd", Column::F64(|r| r.cost_usd)),
    ("cost_source", Column::Str(|r| &r.cost_source)),
    ("tokens_in", Column::U64(|r| r.tokens_in)),
    ("tokens_out", Column::U64(|r| r.tokens_out)),
    ("tokens_cache_read", Column::U64(|r| r.tokens_cache_read)),
    ("tokens_reasoning", Column::U64(|r| r.tokens_reasoning)),
    ("setup_ms", Column::U64(|r| r.setup_ms)),
    ("agent_ms", Column::U64(|r| r.agent_ms)),
    ("verify_ms", Column::U64(|r| r.verify_ms)),
    ("started_at", Column::OptStr(|r| r.started_at.as_deref())),
    ("ended_at", Column::OptStr(|r| r.ended_at.as_deref())),
    ("exit_code", Column::OptI32(|r| r.exit_code)),
    ("error", Column::OptStr(|r| r.error.as_deref())),
    ("reward_json", Column::RewardJson),
];

impl Column {
    fn field(&self, name: &str) -> Field {
        let (data_type, nullable) = match self {
            Self::Str(_) => (DataType::Utf8, false),
            Self::OptStr(_) | Self::RewardJson => (DataType::Utf8, true),
            Self::U32(_) => (DataType::UInt32, false),
            Self::U64(_) => (DataType::UInt64, false),
            Self::F64(_) => (DataType::Float64, false),
            Self::OptI32(_) => (DataType::Int32, true),
            Self::OptF64(_) => (DataType::Float64, true),
            Self::OptBool(_) => (DataType::Boolean, true),
        };
        Field::new(name, data_type, nullable)
    }

    fn array(&self, rows: &[TrialRecord]) -> Result<ArrayRef> {
        let array: ArrayRef = match self {
            Self::Str(get) => Arc::new(StringArray::from_iter_values(rows.iter().map(get))),
            Self::OptStr(get) => Arc::new(rows.iter().map(get).collect::<StringArray>()),
            Self::U32(get) => Arc::new(UInt32Array::from_iter_values(rows.iter().map(get))),
            Self::U64(get) => Arc::new(UInt64Array::from_iter_values(rows.iter().map(get))),
            Self::F64(get) => Arc::new(Float64Array::from_iter_values(rows.iter().map(get))),
            Self::OptI32(get) => Arc::new(rows.iter().map(get).collect::<Int32Array>()),
            Self::OptF64(get) => Arc::new(rows.iter().map(get).collect::<Float64Array>()),
            Self::OptBool(get) => Arc::new(rows.iter().map(get).collect::<BooleanArray>()),
            Self::RewardJson => Arc::new(reward_json_array(rows)?),
        };
        Ok(array)
    }
}

fn reward_json_array(rows: &[TrialRecord]) -> Result<StringArray> {
    let mut builder = StringBuilder::with_capacity(rows.len(), rows.len() * 128);
    let mut json = Vec::with_capacity(256);
    for row in rows {
        match &row.reward {
            Some(reward) => {
                ensure!(
                    reward.metrics.values().all(|v| v.is_finite()),
                    "non-finite metric for trial {}",
                    row.trial_id
                );
                json.clear();
                serde_json::to_writer(&mut json, reward)
                    .with_context(|| format!("serialize reward of trial {}", row.trial_id))?;
                builder.append_value(std::str::from_utf8(&json)?);
            }
            None => builder.append_null(),
        }
    }
    Ok(builder.finish())
}

fn trial_schema() -> SchemaRef {
    Arc::new(Schema::new(
        COLUMNS
            .iter()
            .map(|(name, column)| column.field(name))
            .collect::<Vec<_>>(),
    ))
}

fn writer_properties() -> Result<WriterProperties> {
    let mut props =
        WriterProperties::builder().set_compression(Compression::ZSTD(ZstdLevel::try_new(1)?));
    // Nearly unique per row, so building a dictionary is wasted work.
    for name in ["trial_id", "started_at", "ended_at"] {
        props = props.set_column_dictionary_enabled(ColumnPath::from(name), false);
    }
    // Min/max of free text never prunes anything.
    for name in ["error", "reward_json"] {
        props =
            props.set_column_statistics_enabled(ColumnPath::from(name), EnabledStatistics::None);
    }
    Ok(props.build())
}

/// Writes `trials` to `path`, replacing any existing file.
///
/// The file is written to a sibling and renamed into place, so readers never see a partial export
/// and a failed export leaves the previous file untouched. The parent directory must exist.
pub fn write_trials_parquet(path: impl AsRef<Path>, trials: &[TrialRecord]) -> Result<()> {
    let path = path.as_ref();
    crate::store::atomic_write_with(path, |file| {
        write_file(file.try_clone()?, trials).map_err(std::io::Error::other)
    })
    .with_context(|| format!("write {}", path.display()))
}

fn write_file(file: File, trials: &[TrialRecord]) -> Result<()> {
    let schema = trial_schema();
    let props = Arc::new(writer_properties()?);
    let parquet_schema = ArrowSchemaConverter::new()
        .with_coerce_types(props.coerce_types())
        .convert(&schema)?;
    let mut writer = SerializedFileWriter::new(file, parquet_schema.root_schema_ptr(), props)?;
    let factory = ArrowRowGroupWriterFactory::try_new(&writer, Arc::clone(&schema))?;

    for (index, rows) in trials.chunks(ROW_GROUP_ROWS).enumerate() {
        let column_writers = factory.create_column_writers(index)?;
        ensure!(
            column_writers.len() == COLUMNS.len(),
            "expected one parquet writer per column"
        );
        // Columns are independent, so each is converted, encoded and compressed on its own core.
        let chunks = column_writers
            .into_par_iter()
            .zip(COLUMNS.par_iter())
            .enumerate()
            .map(|(i, (writer, (name, column)))| {
                encode_column(writer, schema.field(i), column, rows)
                    .with_context(|| format!("encode column {name}"))
            })
            .collect::<Result<Vec<_>>>()?;

        let mut row_group = writer.next_row_group()?;
        for chunk in chunks {
            chunk.append_to_row_group(&mut row_group)?;
        }
        row_group.close()?;
    }
    writer.close()?;
    Ok(())
}

fn encode_column(
    mut writer: ArrowColumnWriter,
    field: &Field,
    column: &Column,
    rows: &[TrialRecord],
) -> Result<ArrowColumnChunk> {
    for batch in rows.chunks(BATCH_ROWS) {
        for leaf in compute_leaves(field, &column.array(batch)?)? {
            writer.write(&leaf)?;
        }
    }
    Ok(writer.close()?)
}

/// Reads every trial from `path` in file order.
///
/// Columns are matched by name, so column order does not matter and unknown columns are ignored.
pub fn read_trials_parquet(path: impl AsRef<Path>) -> Result<Vec<TrialRecord>> {
    let path = path.as_ref();
    read_file(path).with_context(|| format!("read {}", path.display()))
}

fn read_file(path: &Path) -> Result<Vec<TrialRecord>> {
    let reader = ParquetRecordBatchReaderBuilder::try_new(File::open(path)?)?
        .with_batch_size(BATCH_ROWS)
        .build()?;
    let mut trials = Vec::new();
    for batch in reader {
        decode_batch(&batch?, &mut trials)?;
    }
    Ok(trials)
}

fn decode_batch(batch: &RecordBatch, trials: &mut Vec<TrialRecord>) -> Result<()> {
    let trial_id = required(batch, "trial_id", strings)?;
    let run_id = required(batch, "run_id", strings)?;
    let task_id = required(batch, "task_id", strings)?;
    let model = required(batch, "model", strings)?;
    let harness = required(batch, "harness", strings)?;
    let mod_name = required(batch, "mod_name", strings)?;
    let mod_digest = required(batch, "mod_digest", strings)?;
    let engine_kind = required(batch, "engine_kind", strings)?;
    let attempt = required(batch, "attempt", primitives::<UInt32Type>)?;
    let status = required(batch, "status", strings)?;
    let cost_usd = required(batch, "cost_usd", primitives::<Float64Type>)?;
    let cost_source = required(batch, "cost_source", strings)?;
    let tokens_in = required(batch, "tokens_in", primitives::<UInt64Type>)?;
    let tokens_out = required(batch, "tokens_out", primitives::<UInt64Type>)?;
    let tokens_cache_read = required(batch, "tokens_cache_read", primitives::<UInt64Type>)?;
    let tokens_reasoning = required(batch, "tokens_reasoning", primitives::<UInt64Type>)?;
    let setup_ms = required(batch, "setup_ms", primitives::<UInt64Type>)?;
    let agent_ms = required(batch, "agent_ms", primitives::<UInt64Type>)?;
    let verify_ms = required(batch, "verify_ms", primitives::<UInt64Type>)?;
    let started_at = nullable(batch, "started_at", strings)?;
    let ended_at = nullable(batch, "ended_at", strings)?;
    let exit_code = nullable(batch, "exit_code", primitives::<Int32Type>)?;
    let error = nullable(batch, "error", strings)?;
    let reward = nullable(batch, "reward", primitives::<Float64Type>)?;
    let passed = nullable(batch, "passed", booleans)?;
    let reward_json = nullable(batch, "reward_json", strings)?;

    trials.reserve(batch.num_rows());
    for i in 0..batch.num_rows() {
        let reward = if reward_json.is_valid(i) {
            let decoded = decode_reward(
                reward_json.value(i),
                reward.is_valid(i).then(|| reward.value(i)),
                passed.is_valid(i).then(|| passed.value(i)),
            );
            Some(decoded.with_context(|| format!("decode reward of trial {}", trial_id.value(i)))?)
        } else {
            None
        };
        trials.push(TrialRecord {
            trial_id: trial_id.value(i).to_owned(),
            run_id: run_id.value(i).to_owned(),
            task_id: task_id.value(i).to_owned(),
            model: model.value(i).to_owned(),
            harness: harness.value(i).to_owned(),
            mod_name: mod_name.value(i).to_owned(),
            mod_digest: mod_digest.value(i).to_owned(),
            engine_kind: engine_kind.value(i).to_owned(),
            attempt: attempt.value(i),
            status: status
                .value(i)
                .parse::<TrialStatus>()
                .with_context(|| format!("decode status of trial {}", trial_id.value(i)))?,
            reward,
            cost_usd: cost_usd.value(i),
            cost_source: cost_source.value(i).to_owned(),
            tokens_in: tokens_in.value(i),
            tokens_out: tokens_out.value(i),
            tokens_cache_read: tokens_cache_read.value(i),
            tokens_reasoning: tokens_reasoning.value(i),
            setup_ms: setup_ms.value(i),
            agent_ms: agent_ms.value(i),
            verify_ms: verify_ms.value(i),
            started_at: optional_string(started_at, i),
            ended_at: optional_string(ended_at, i),
            exit_code: exit_code.is_valid(i).then(|| exit_code.value(i)),
            error: optional_string(error, i),
        });
    }
    Ok(())
}

/// Rebuilds a reward from its JSON, taking `reward` and `passed` from their typed columns.
///
/// JSON has no NaN or infinity (serde_json writes `null`), and its default float parser can be off
/// by one ULP. The typed column is exact.
fn decode_reward(json: &str, reward: Option<f64>, passed: Option<bool>) -> Result<RewardRecord> {
    let reward = reward.context("reward column is null but reward_json is set")?;
    let passed = passed.context("passed column is null but reward_json is set")?;
    let mut record: RewardRecord = if reward.is_finite() {
        serde_json::from_str(json)?
    } else {
        let mut value: serde_json::Value = serde_json::from_str(json)?;
        value
            .as_object_mut()
            .context("reward_json is not an object")?
            .insert("reward".to_owned(), serde_json::Value::from(0.0_f64));
        serde_json::from_value(value)?
    };
    record.reward = reward;
    record.passed = passed;
    Ok(record)
}

fn strings(array: &ArrayRef) -> Option<&StringArray> {
    array.as_string_opt::<i32>()
}

fn booleans(array: &ArrayRef) -> Option<&BooleanArray> {
    array.as_boolean_opt()
}

fn primitives<T: ArrowPrimitiveType>(array: &ArrayRef) -> Option<&PrimitiveArray<T>> {
    array.as_primitive_opt::<T>()
}

fn nullable<'a, A: Array>(
    batch: &'a RecordBatch,
    name: &str,
    downcast: impl FnOnce(&'a ArrayRef) -> Option<&'a A>,
) -> Result<&'a A> {
    let array = batch
        .column_by_name(name)
        .with_context(|| format!("missing column {name}"))?;
    downcast(array)
        .ok_or_else(|| anyhow!("column {name} has unexpected type {}", array.data_type()))
}

fn required<'a, A: Array>(
    batch: &'a RecordBatch,
    name: &str,
    downcast: impl FnOnce(&'a ArrayRef) -> Option<&'a A>,
) -> Result<&'a A> {
    let array = nullable(batch, name, downcast)?;
    ensure!(array.null_count() == 0, "column {name} contains nulls");
    Ok(array)
}

fn optional_string(array: &StringArray, i: usize) -> Option<String> {
    array.is_valid(i).then(|| array.value(i).to_owned())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, Instant};

    use parquet::arrow::ArrowWriter;
    use serde_json::json;

    use super::*;

    fn reward(value: f64, passed: bool) -> RewardRecord {
        let mut record: RewardRecord = serde_json::from_value(json!({
            "reward": 0.0,
            "passed": passed,
            "gates": {},
            "metrics": { "speedup": 1.25 },
            "grader_kind": "script",
        }))
        .unwrap();
        record.reward = value;
        record
    }

    fn trial(i: usize) -> TrialRecord {
        let failed = i.is_multiple_of(7);
        TrialRecord {
            trial_id: format!("trial-{i:08}"),
            run_id: format!("run-{}", i / 10_000),
            task_id: format!("task-{}", i % 89),
            model: ["claude-opus", "gpt", "qwen"][i % 3].to_owned(),
            harness: ["opencode", "codex"][i % 2].to_owned(),
            mod_name: format!("mod-{}", i % 5),
            mod_digest: format!("sha256:{:064x}", i % 5),
            engine_kind: "local-ns".to_owned(),
            attempt: (i % 4) as u32,
            status: TrialStatus::default(),
            reward: (!failed).then(|| reward((i % 11) as f64 / 10.0, i.is_multiple_of(2))),
            cost_usd: i as f64 * 0.000_123,
            cost_source: "reported".to_owned(),
            tokens_in: i as u64 * 31,
            tokens_out: i as u64 * 7,
            tokens_cache_read: i as u64 * 17,
            tokens_reasoning: i as u64 % 4096,
            setup_ms: i as u64 % 250,
            agent_ms: i as u64 % 600_000,
            verify_ms: i as u64 % 9_000,
            started_at: Some(format!(
                "2026-01-01T{:02}:{:02}:{:02}Z",
                i / 3600 % 24,
                i / 60 % 60,
                i % 60
            )),
            ended_at: (!failed).then(|| "2026-01-02T00:00:00Z".to_owned()),
            exit_code: (!failed).then_some((i % 3) as i32 - 1),
            error: failed.then(|| format!("agent timed out after {i} ms")),
        }
    }

    fn trials(count: usize) -> Vec<TrialRecord> {
        (0..count).map(trial).collect()
    }

    fn round_trip(trials: &[TrialRecord]) -> Vec<TrialRecord> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("results.parquet");
        write_trials_parquet(&path, trials).unwrap();
        read_trials_parquet(&path).unwrap()
    }

    /// Writes an arbitrary batch, standing in for a file produced by another tool.
    fn write_batch(path: &Path, schema: SchemaRef, columns: Vec<ArrayRef>) {
        let batch = RecordBatch::try_new(schema.clone(), columns).unwrap();
        let mut writer = ArrowWriter::try_new(File::create(path).unwrap(), schema, None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
    }

    fn arrays(rows: &[TrialRecord]) -> Vec<ArrayRef> {
        COLUMNS
            .iter()
            .map(|(_, column)| column.array(rows).unwrap())
            .collect()
    }

    #[test]
    fn round_trips_empty_default_and_mixed_rows() {
        assert!(round_trip(&[]).is_empty());
        let default = [TrialRecord::default()];
        assert_eq!(round_trip(&default), default);
        let mixed = trials(1_000);
        assert_eq!(round_trip(&mixed), mixed);
    }

    #[test]
    fn round_trips_extreme_values() {
        let mut row = trial(1);
        row.trial_id = String::new();
        row.model = "模型 \u{1f980} \"quoted\"\n\0".to_owned();
        row.error = Some("x".repeat(2 << 20));
        row.started_at = Some(String::new());
        row.ended_at = None;
        row.exit_code = Some(i32::MIN);
        row.attempt = u32::MAX;
        row.tokens_in = u64::MAX;
        row.tokens_out = i64::MAX as u64 + 1;
        row.agent_ms = u64::MAX;
        row.cost_usd = f64::MIN_POSITIVE;
        row.reward = Some(reward(0.1 + 0.2, true));
        let rows = [row];
        assert_eq!(round_trip(&rows), rows);
    }

    #[test]
    fn round_trips_every_known_status() {
        use TrialStatus::*;
        let statuses = [
            Queued,
            Preparing,
            RunningAgent,
            Grading,
            Passed,
            Failed,
            Errored,
            TimedOut,
            Cancelled,
        ];
        let rows: Vec<_> = statuses
            .into_iter()
            .enumerate()
            .map(|(i, status)| TrialRecord { status, ..trial(i) })
            .collect();
        assert_eq!(round_trip(&rows), rows);
    }

    #[test]
    fn preserves_non_finite_floats() {
        let rows: Vec<_> = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY]
            .into_iter()
            .map(|value| TrialRecord {
                cost_usd: value,
                reward: Some(reward(value, false)),
                ..trial(1)
            })
            .collect();
        let read = round_trip(&rows);
        assert_eq!(read.len(), rows.len());
        for (got, want) in read.iter().zip(&rows) {
            assert_eq!(got.cost_usd.to_bits(), want.cost_usd.to_bits());
            let got = got.reward.as_ref().unwrap().reward;
            let want = want.reward.as_ref().unwrap().reward;
            assert_eq!(got.to_bits(), want.to_bits());
        }
    }

    #[test]
    fn preserves_order_across_row_groups() {
        let rows = trials(ROW_GROUP_ROWS + BATCH_ROWS + 1);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("results.parquet");
        write_trials_parquet(&path, &rows).unwrap();
        let builder = ParquetRecordBatchReaderBuilder::try_new(File::open(&path).unwrap()).unwrap();
        assert_eq!(builder.metadata().num_row_groups(), 2);
        // Not assert_eq: a failure would print 130k records.
        assert!(read_trials_parquet(&path).unwrap() == rows);
    }

    #[test]
    fn file_has_typed_zstd_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("results.parquet");
        write_trials_parquet(&path, &trials(100)).unwrap();

        let builder = ParquetRecordBatchReaderBuilder::try_new(File::open(&path).unwrap()).unwrap();
        assert_eq!(builder.schema().fields(), trial_schema().fields());
        for column in builder.metadata().row_group(0).columns() {
            assert!(
                matches!(column.compression(), Compression::ZSTD(_)),
                "{} is not ZSTD",
                column.column_path()
            );
        }
    }

    #[test]
    fn replaces_existing_file_without_leaving_staging_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("results.parquet");
        write_trials_parquet(&path, &trials(500)).unwrap();
        let rows = trials(3);
        write_trials_parquet(&path, &rows).unwrap();
        assert_eq!(read_trials_parquet(&path).unwrap(), rows);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn failed_write_cleans_up_staging_file() {
        let dir = tempfile::tempdir().unwrap();
        // Renaming a file over a directory fails after the export has been fully written.
        let path = dir.path().join("results.parquet");
        fs::create_dir(&path).unwrap();
        assert!(write_trials_parquet(&path, &trials(3)).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        assert!(write_trials_parquet(dir.path().join("missing/results.parquet"), &[]).is_err());
    }

    #[test]
    fn bad_metrics_cannot_replace_the_last_readable_export() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("results.parquet");
        let mut row = trial(1);
        write_trials_parquet(&path, std::slice::from_ref(&row)).unwrap();
        row.reward
            .as_mut()
            .unwrap()
            .metrics
            .insert("x".into(), f64::NAN);
        assert!(write_trials_parquet(&path, &[row]).is_err());
        assert_eq!(read_trials_parquet(&path).unwrap(), [trial(1)]);
    }

    #[test]
    fn rejects_missing_and_corrupt_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("results.parquet");
        let error = read_trials_parquet(&path).unwrap_err();
        assert!(format!("{error:#}").contains("results.parquet"));

        fs::write(&path, b"not a parquet file").unwrap();
        assert!(read_trials_parquet(&path).is_err());

        write_trials_parquet(&path, &trials(100)).unwrap();
        let bytes = fs::read(&path).unwrap();
        fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
        assert!(read_trials_parquet(&path).is_err());
    }

    #[test]
    fn reads_reordered_and_extra_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("results.parquet");
        let rows = trials(20);
        let mut fields: Vec<_> = trial_schema().fields().iter().cloned().collect();
        let mut columns = arrays(&rows);
        fields.push(Arc::new(Field::new("extra", DataType::Int32, false)));
        columns.push(Arc::new(Int32Array::from(vec![1; rows.len()])));
        fields.reverse();
        columns.reverse();
        write_batch(&path, Arc::new(Schema::new(fields)), columns);
        assert_eq!(read_trials_parquet(&path).unwrap(), rows);
    }

    #[test]
    fn reports_missing_mistyped_and_invalid_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("results.parquet");
        let rows = trials(1);
        let index = |name: &str| COLUMNS.iter().position(|(n, _)| *n == name).unwrap();
        let read_error = || format!("{:#}", read_trials_parquet(&path).unwrap_err());

        let mut fields: Vec<_> = trial_schema().fields().iter().cloned().collect();
        let mut columns = arrays(&rows);
        fields.remove(index("model"));
        columns.remove(index("model"));
        write_batch(&path, Arc::new(Schema::new(fields)), columns);
        assert!(read_error().contains("missing column model"));

        let mut fields: Vec<_> = trial_schema().fields().iter().cloned().collect();
        let mut columns = arrays(&rows);
        fields[index("attempt")] = Arc::new(Field::new("attempt", DataType::Utf8, false));
        columns[index("attempt")] = Arc::new(StringArray::from(vec!["1"]));
        write_batch(&path, Arc::new(Schema::new(fields)), columns);
        assert!(read_error().contains("column attempt has unexpected type"));

        let mut columns = arrays(&rows);
        columns[index("status")] = Arc::new(StringArray::from(vec!["no-such-status"]));
        write_batch(&path, trial_schema(), columns);
        assert!(read_error().contains("decode status of trial trial-00000000"));
    }

    /// SPEC budget: more than 500k rows/s. Only enforced in optimized builds; debug builds check
    /// correctness and print the rate.
    #[test]
    fn exports_100k_rows_within_budget() {
        const ROWS: usize = 100_000;
        let rows = trials(ROWS);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("results.parquet");

        // Best of five, since other tests compete for the same cores.
        let best = (0..5)
            .map(|_| {
                let start = Instant::now();
                write_trials_parquet(&path, &rows).unwrap();
                start.elapsed()
            })
            .min()
            .unwrap_or(Duration::MAX);
        let rate = ROWS as f64 / best.as_secs_f64();
        eprintln!("parquet export: {rate:.0} rows/s ({best:?} for {ROWS} rows)");

        let start = Instant::now();
        let decoded = read_trials_parquet(&path).unwrap();
        let read_rate = ROWS as f64 / start.elapsed().as_secs_f64();
        eprintln!("parquet read: {read_rate:.0} rows/s");
        assert!(decoded == rows);
        if !cfg!(debug_assertions) {
            assert!(rate > 500_000.0, "export ran at {rate:.0} rows/s");
        }
    }
}
