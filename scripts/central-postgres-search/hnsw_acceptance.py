"""Приёмочная матрица HNSW для `serving_semantic` (PG 18.7 / pgvector 0.8.7).

Узкий stdlib-harness: только `psql`/`pg_dump` и собранный бинарь, без новых
зависимостей. Работает исключительно с отдельной копией-БД: живая схема
`bsl_reference`/`bsl_niagara_ut` не читается на запись и не мутируется.

Подкоманды:

    load     восстановить копию схемы, урезать до подмножества, нарезать срезы
    build    admin migrate --semantic-hnsw on на копии: время, размеры, WAL
    queries  exact/ANN матрица: p50/p95, recall@10 с ties, unforced EXPLAIN
    publish  publish full/delta/republish с индексом и без, сверка каталога
    report   свести JSON в reports/serving-semantic-hnsw/acceptance.md

Пороги (I8–I10 плана; в архитектуре — I7–I9):

    recall@10 mean >= 0.95 в каждом срезе и p05 >= 0.90;
    большие срезы: unforced HNSW в плане, p50/p95 <= 0.5 exact;
    узкие срезы и фоновая публикация: p95 <= 1.2 exact;
    publish serving-фаза: p95 <= 2.0 без индекса;
    off убирает индекс, отдаёт exact и не теряет данные, on строит заново.

Секрет DSN в отчёт и в командную историю не попадает: наружу пишется только
`host/dbname` без пароля.
"""

import argparse
import concurrent.futures
import datetime
import json
import math
import os
import re
import statistics
import subprocess
import tempfile
import time

LIVE_SCHEMAS = {"bsl_reference", "bsl_niagara_ut", "public"}

# PostgreSQL cuts identifiers at NAMEDATALEN - 1.
IDENTIFIER_LIMIT = 63

# Срезы относительно полного набора строк индексируемой размерности.
SLICES = {
    "100": 1000,
    "10": 100,
    "1": 10,
    "0.1": 1,
}

DEFAULT_LIMIT = 10
DEFAULT_PASSES = 5
DEFAULT_CONCURRENCY = (1, 12)
DEFAULT_QUERIES = 200

RECALL_MEAN_MIN = 0.95
RECALL_P05_MIN = 0.90
LARGE_SLICE_RATIO_MAX = 0.5
NARROW_SLICE_RATIO_MAX = 1.2
PUBLISH_P95_SERVING_MS = 2000.0
LARGE_SLICES = ("100", "10")

PHASE_LINE = re.compile(
    r"\[\d+/\d+\]\s+(?P<phase>.+?)\s+done in\s+(?P<value>\d+(?:\.\d+)?)(?P<unit>ms|s)"
    r"(?:\s+\((?P<rows>\d+) rows\))?"
)
TOTAL_LINE = re.compile(
    r"\bDone in\s+(?P<value>\d+(?:\.\d+)?)(?P<unit>ms|s)\s+—\s+total\s+(?P<rows>\d+) rows"
)


# --------------------------------------------------------------------------- #
# Чистые функции: их проверяет scripts/test_hnsw_acceptance.py
# --------------------------------------------------------------------------- #


def nearest_rank(values, percentile):
    """Nearest-rank процентиль (без интерполяции), как в методике архитектуры."""
    if not values:
        return None
    if not 0 < percentile <= 100:
        raise ValueError("percentile must be in (0, 100]")
    ordered = sorted(values)
    rank = max(1, math.ceil(percentile / 100.0 * len(ordered)))
    return ordered[rank - 1]


def parse_duration(value, unit):
    number = float(value)
    if unit == "s":
        return number * 1000.0
    return number


def parse_publish_phases(text):
    """Фазы semantic serving из уже печатаемых строк publish.

    Возвращает `{"phases": {name: ms}, "total_ms": float|None, "total_rows": int|None}`.
    Поля `total_*` есть только у строки `Done in …`; её отсутствие — не ошибка
    парсера, а признак прерванного прогона, и это видно вызывающему.
    """
    phases = {}
    total_ms = None
    total_rows = None
    for line in text.splitlines():
        match = PHASE_LINE.search(line)
        if match:
            phases[match.group("phase").strip()] = parse_duration(
                match.group("value"), match.group("unit")
            )
            continue
        match = TOTAL_LINE.search(line)
        if match:
            total_ms = parse_duration(match.group("value"), match.group("unit"))
            total_rows = int(match.group("rows"))
    return {"phases": phases, "total_ms": total_ms, "total_rows": total_rows}


def serving_phase_ms(parsed):
    """Длительность всей semantic serving-фазы из фаз publish.

    Верхняя граница по сумме фаз: фазы идут последовательно, но конкурирующая
    нагрузка может их перекрыть, поэтому сумма — консервативная оценка.
    """
    if not parsed["phases"]:
        return None
    return sum(parsed["phases"].values())


def recall_at_k(exact, ann, k=DEFAULT_LIMIT):
    """Доля попаданий в top-k с допуском на ties.

    `exact`/`ann` — списки `(key, distance)`, упорядоченные по возрастанию
    расстояния. Ключ считается попаданием, если он входит в точный top-k ИЛИ
    его расстояние не хуже расстояния точного k-го: эквивалентный по расстоянию
    результат не штрафуется (это и есть ties на границе top-k).
    """
    exact_top = exact[:k]
    if not exact_top:
        return None
    threshold = exact_top[-1][1]
    allowed = {key for key, _ in exact_top}
    allowed |= {key for key, distance in ann if distance <= threshold + 1e-9}
    matched = sum(1 for key, _ in ann[:k] if key in allowed)
    return matched / len(exact_top)


def slice_mask(fraction):
    """Модуль хеша для среза: доля строк, у которых `hash % 1000 < mask`."""
    return SLICES[str(fraction)]


def recall_verdict(per_slice):
    """I8: mean >= 0.95 в каждом срезе, p05 >= 0.90."""
    problems = []
    for name, recalls in per_slice.items():
        usable = [value for value in recalls if value is not None]
        if not usable:
            continue
        mean = statistics.fmean(usable)
        p05 = nearest_rank(usable, 5)
        if mean < RECALL_MEAN_MIN:
            problems.append(f"slice {name}: mean recall {mean:.3f} < {RECALL_MEAN_MIN}")
        if p05 < RECALL_P05_MIN:
            problems.append(f"slice {name}: p05 recall {p05:.3f} < {RECALL_P05_MIN}")
    return problems


def timing_verdict(per_slice):
    """I9: большие срезы p50/p95 <= 0.5 exact; узкие p95 <= 1.2 exact."""
    problems = []
    for name, metrics in per_slice.items():
        exact_p50 = metrics.get("exact_p50_ms")
        exact_p95 = metrics.get("exact_p95_ms")
        ann_p50 = metrics.get("ann_p50_ms")
        ann_p95 = metrics.get("ann_p95_ms")
        if None in (exact_p50, exact_p95, ann_p50, ann_p95) or exact_p95 == 0:
            continue
        ratio_p50 = ann_p50 / exact_p50 if exact_p50 else math.inf
        ratio_p95 = ann_p95 / exact_p95 if exact_p95 else math.inf
        limit = LARGE_SLICE_RATIO_MAX if name in LARGE_SLICES else NARROW_SLICE_RATIO_MAX
        if ratio_p50 > limit:
            problems.append(f"slice {name}: p50 {ratio_p50:.2f} > {limit} of exact")
        if ratio_p95 > limit:
            problems.append(f"slice {name}: p95 {ratio_p95:.2f} > {limit} of exact")
        if name in LARGE_SLICES and not metrics.get("ann_plan_uses_hnsw"):
            problems.append(f"slice {name}: the unforced ANN plan has no HNSW index scan")
    return problems


def publish_verdict(batches):
    """I10: serving-фаза publish p95 <= 2.0 без индекса; каталог совпадал с меткой."""
    problems = []
    without = [
        batch["serving_ms"]
        for batch in batches
        if batch["catalog"] == "none" and batch.get("serving_ms") is not None
    ]
    if not without:
        problems.append("publish: no valid batch without the index")
    else:
        p95 = nearest_rank(without, 95)
        if p95 > PUBLISH_P95_SERVING_MS:
            problems.append(
                f"publish: serving p95 {p95:.0f}ms > {PUBLISH_P95_SERVING_MS:.0f}ms without the index"
            )
    for batch in batches:
        if not batch.get("catalog_matches"):
            problems.append(
                f"publish: batch {batch['label']} ran while the catalog said {batch['catalog']}"
            )
    return problems


def refuse_live_target(schema):
    """Живые схемы ai-01 неприкосновенны; копия обязана быть отдельной."""
    if schema in LIVE_SCHEMAS:
        raise SystemExit(
            f"refusing to touch live schema {schema!r}: the matrix runs on an isolated database copy"
        )


def redact_dsn(dsn):
    """`postgres://user:secret@host:port/db` -> `host:port/db`, без секрета."""
    match = re.match(r"^[a-z]+://(?:[^@/]*@)?(?P<rest>[^?]+)", dsn)
    return match.group("rest") if match else "<dsn>"


# --------------------------------------------------------------------------- #
# Исполнение SQL
# --------------------------------------------------------------------------- #


def psql(dsn, sql, timeout=600):
    """Выполнить SQL и вернуть stdout (tuples-only, unaligned)."""
    result = subprocess.run(
        ["psql", dsn, "-X", "-A", "-t", "-v", "ON_ERROR_STOP=1", "-c", sql],
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    if result.returncode != 0:
        raise RuntimeError(f"psql failed: {result.stderr.strip()}")
    return result.stdout


def psql_one(dsn, sql, timeout=600):
    return psql(dsn, sql, timeout=timeout).strip()


def psql_script(dsn, script, timeout=3600):
    with tempfile.NamedTemporaryFile("w", suffix=".sql", delete=False) as handle:
        handle.write(script)
        path = handle.name
    try:
        result = subprocess.run(
            ["psql", dsn, "-X", "-v", "ON_ERROR_STOP=1", "-f", path],
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        if result.returncode != 0:
            raise RuntimeError(f"psql script failed: {result.stderr.strip()}")
        return result.stdout
    finally:
        os.unlink(path)


def timed(call):
    started = time.monotonic()
    value = call()
    return value, (time.monotonic() - started) * 1000.0


def managed_index_name(schema):
    """Имя управляемого индекса ровно в том виде, в каком его хранит PostgreSQL.

    `CREATE INDEX` пишет имя без кавычек, поэтому сервер складывает его в нижний регистр и
    режет на 63 байтах. Сравнение каталога с неусёченным литералом не находит объект.
    """
    name = f"idx_{schema}_serving_semantic_hnsw".lower()
    raw = name.encode()
    if len(raw) <= IDENTIFIER_LIMIT:
        return name
    cut = raw[:IDENTIFIER_LIMIT]
    while cut:
        try:
            return cut.decode()
        except UnicodeDecodeError:
            cut = cut[:-1]
    return ""


def index_state(dsn, schema):
    """`index` — валидный частичный HNSW; `none` — объекта нет; иначе — описание."""
    name = managed_index_name(schema)
    sql = f"""
        SELECT CASE
                 WHEN c.oid IS NULL THEN 'none'
                 WHEN NOT i.indisvalid OR NOT i.indisready THEN 'invalid'
                 WHEN am.amname = 'hnsw' THEN 'index'
                 ELSE 'foreign'
               END
          FROM pg_class c
          JOIN pg_namespace n ON n.oid = c.relnamespace
          LEFT JOIN pg_index i ON i.indexrelid = c.oid
          LEFT JOIN pg_am am ON am.oid = c.relam
         WHERE n.nspname = '{schema}' AND c.relname = '{name}'
    """
    rows = psql(dsn, sql).strip().splitlines()
    return rows[0] if rows else "none"


def require_index_state(dsn, schema, expected, label):
    actual = index_state(dsn, schema)
    if actual != expected:
        raise SystemExit(f"batch {label}: catalog says {actual!r}, expected {expected!r}")
    return actual


def table_facts(dsn, schema):
    sql = f"""
        SELECT (SELECT count(*) FROM {schema}.serving_semantic),
               (SELECT count(*) FROM {schema}.serving_semantic
                 WHERE dimension = (SELECT value::integer FROM {schema}._schema_metadata_
                                      WHERE setting = 'embedding_dimension')),
               (SELECT value FROM {schema}._schema_metadata_ WHERE setting = 'embedding_model'),
               (SELECT value::integer FROM {schema}._schema_metadata_
                 WHERE setting = 'embedding_dimension'),
               (SELECT value::integer FROM {schema}._schema_metadata_ WHERE setting = 'schema_version')
    """
    rows, _ = timed(lambda: psql(dsn, sql))
    total, indexed, model, dimension, version = rows.strip().split("|")
    return {
        "rows": int(total),
        "indexed_rows": int(indexed),
        "model": model,
        "dimension": int(dimension),
        "schema_version": int(version),
    }


def server_facts(dsn):
    sql = """
        SELECT current_setting('server_version'),
               (SELECT extversion FROM pg_extension WHERE extname = 'vector'),
               current_setting('maintenance_work_mem'),
               current_setting('work_mem'),
               current_setting('max_parallel_maintenance_workers'),
               current_setting('max_connections')
    """
    rows = psql(dsn, sql).strip().split("|")
    return {
        "postgres": rows[0],
        "pgvector": rows[1],
        "maintenance_work_mem": rows[2],
        "work_mem": rows[3],
        "max_parallel_maintenance_workers": rows[4],
        "max_connections": rows[5],
    }


# --------------------------------------------------------------------------- #
# load
# --------------------------------------------------------------------------- #


def corpus_digest(dsn, schema):
    """SHA-256 логической строки корпуса — воспроизводимость срезов и запросов."""
    import hashlib

    digest = hashlib.sha256()
    with tempfile.TemporaryDirectory() as temp:
        query = (
            "COPY (SELECT snapshot_id, model_id, dimension, collection, root_id, path, ordinal, "
            "md5(embedding::text) FROM {schema}.serving_semantic ORDER BY 1,2,3,4,5,6,7) TO STDOUT"
        ).format(schema=schema)
        result = subprocess.run(
            ["psql", dsn, "-X", "-c", query],
            capture_output=True,
            timeout=3600,
        )
        if result.returncode != 0:
            raise RuntimeError(f"corpus digest failed: {result.stderr.decode(errors='replace')}")
        digest.update(result.stdout)
    return digest.hexdigest()


def make_slices(dsn, schema, dimension, alt_dimension):
    """Срезы 100/10/1/0.1%, другая модель той же D, другая D, collection.

    Строки не копируются: меняется только `snapshot_id`/`model_id` в копии, чтобы
    фильтр поиска совпал с измеряемым срезом. Идентификаторы вымышленные.
    """
    statements = []
    for name in ("100", *SLICES.keys(), "other-model", "other-dim", "collection"):
        statements.append(
            f"""INSERT INTO {schema}.snapshots (id, corpus)
                  VALUES ('hnsw-slice-{name}', 'workspace-code')
                  ON CONFLICT (id) DO NOTHING;"""
        )
    # Срез 100% — это ОДИН снапшот (самый большой с этой D), а не все строки сразу: перенос
    # строк разных снапшотов в один id столкнул бы их первичные ключи. Меньшие срезы
    # вырезаются из него; остальные снапшоты остаются нетронутыми.
    statements.append(
        f"""UPDATE {schema}.serving_semantic SET snapshot_id = 'hnsw-slice-100'
             WHERE dimension = {dimension}
               AND snapshot_id = (
                   SELECT snapshot_id FROM {schema}.serving_semantic
                    WHERE dimension = {dimension}
                    GROUP BY snapshot_id
                    ORDER BY count(*) DESC, snapshot_id
                    LIMIT 1)"""
    )
    for name, mask in SLICES.items():
        if mask >= 1000:
            continue
        statements.append(
            f"""UPDATE {schema}.serving_semantic
                   SET snapshot_id = 'hnsw-slice-{name}'
                 WHERE snapshot_id = 'hnsw-slice-100'
                   AND abs(hashtext(root_id || ':' || path || ':' || ordinal)) % 1000 < {mask};"""
        )
    statements.append(
        f"""UPDATE {schema}.serving_semantic
               SET model_id = 'hnsw-alt-model', snapshot_id = 'hnsw-slice-other-model'
             WHERE snapshot_id = 'hnsw-slice-1' AND dimension = {dimension}
               AND abs(hashtext(path)) % 10 = 0;"""
    )
    statements.append(
        f"""UPDATE {schema}.serving_semantic
               SET snapshot_id = 'hnsw-slice-collection'
             WHERE snapshot_id = 'hnsw-slice-1' AND collection = 'code'
               AND abs(hashtext(path)) % 10 = 0;"""
    )
    if alt_dimension and alt_dimension != dimension:
        statements.append(
            f"""INSERT INTO {schema}.serving_semantic
                    (snapshot_id, collection, root_id, path, ordinal, symbol_name, kind,
                     line_start, line_end, model_id, dimension, embedding)
                 SELECT 'hnsw-slice-other-dim', 'code', '', 'src/alt/' || g || '.bsl', 0,
                        'Alt' || g, 'function', 1, 2, 'hnsw-alt-model', {alt_dimension},
                        ARRAY(SELECT random()::real FROM generate_series(1, {alt_dimension}))::vector
                   FROM generate_series(1, 200) AS g;"""
        )
    statements.append(f"ANALYZE {schema}.serving_semantic;")
    psql_script(dsn, "\n".join(statements))


def load_command(args):
    refuse_live_target(args.schema)
    if args.copy_dsn == args.source_dsn:
        raise SystemExit("the copy DSN must differ from the source: the matrix never mutates the pilot")

    facts_source = server_facts(args.source_dsn)
    dump = subprocess.run(
        ["pg_dump", args.source_dsn, "-n", args.schema, "--no-owner", "--no-privileges"],
        capture_output=True,
        timeout=3600,
    )
    if dump.returncode != 0:
        raise SystemExit(f"pg_dump failed: {dump.stderr.decode(errors='replace')}")
    psql_script(
        args.copy_dsn,
        f"DROP SCHEMA IF EXISTS {args.schema} CASCADE;\nCREATE EXTENSION IF NOT EXISTS vector;",
    )
    restore = subprocess.run(
        ["psql", args.copy_dsn, "-X", "-v", "ON_ERROR_STOP=1"],
        input=dump.stdout,
        capture_output=True,
        timeout=7200,
    )
    if restore.returncode != 0:
        raise SystemExit(f"restore failed: {restore.stderr.decode(errors='replace')}")

    facts = table_facts(args.copy_dsn, args.schema)
    if args.subset and args.subset < facts["indexed_rows"]:
        psql_script(
            args.copy_dsn,
            f"""DELETE FROM {args.schema}.serving_semantic
                 WHERE ctid NOT IN (
                   SELECT ctid FROM {args.schema}.serving_semantic
                    ORDER BY md5(ctid::text || '{args.seed}')
                    LIMIT {args.subset}
                 );
                 ANALYZE {args.schema}.serving_semantic;""",
        )
        facts = table_facts(args.copy_dsn, args.schema)

    psql_script(
        args.copy_dsn,
        f"INSERT INTO {args.schema}.snapshots (id, corpus) "
        f"VALUES ('hnsw-slice-100', 'workspace-code') ON CONFLICT (id) DO NOTHING;",
    )
    make_slices(args.copy_dsn, args.schema, facts["dimension"], args.alt_dimension)

    payload = {
        "created_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "copy": redact_dsn(args.copy_dsn),
        "source": redact_dsn(args.source_dsn),
        "schema": args.schema,
        "subset": args.subset,
        "seed": args.seed,
        "alt_dimension": args.alt_dimension,
        "server_at_source": facts_source,
        "server_at_copy": server_facts(args.copy_dsn),
        "facts": table_facts(args.copy_dsn, args.schema),
        "corpus_sha256": corpus_digest(args.copy_dsn, args.schema),
        "slice_masks": SLICES,
        "index_slices": {"other-model": "same dimension, other model_id",
                          "other-dim": f"{args.alt_dimension} dimension" if args.alt_dimension else "skipped",
                          "collection": "collection filter"},
    }
    write_work(args.work, "load.json", payload)
    print(json.dumps(payload, ensure_ascii=False, indent=2))


# --------------------------------------------------------------------------- #
# build
# --------------------------------------------------------------------------- #


def run_binary(arguments, timeout=3600):
    return subprocess.run(arguments, capture_output=True, text=True, timeout=timeout)


def build_command(args):
    refuse_live_target(args.schema)
    before = table_facts(args.copy_dsn, args.schema)
    wal_before = psql_one(args.copy_dsn, "SELECT pg_current_wal_lsn()")
    index_relation = f"{args.schema}.{managed_index_name(args.schema)}"

    result = run_binary(
        [
            args.binary,
            "search",
            "baseline",
            "admin",
            "migrate",
            "--baseline-config",
            args.baseline_config,
            "--source-dir",
            args.source_dir,
            "--semantic-hnsw",
            "on",
        ]
    )
    if result.returncode != 0:
        raise SystemExit(f"admin migrate failed: {result.stderr.strip()}")
    wal_after = psql_one(args.copy_dsn, "SELECT pg_current_wal_lsn()")
    wal_bytes = psql_one(
        args.copy_dsn, f"SELECT pg_wal_lsn_diff('{wal_after}', '{wal_before}')::bigint"
    )
    sizes = psql(
        args.copy_dsn,
        f"SELECT pg_total_relation_size('{args.schema}.serving_semantic')::bigint,"
        f"       pg_relation_size('{index_relation}')::bigint",
    ).strip()
    table_bytes, index_bytes = (int(value) for value in sizes.split("|"))
    state = index_state(args.copy_dsn, args.schema)
    if state != "index":
        raise SystemExit(f"admin migrate reported success but the catalog says {state!r}")

    payload = {
        "created_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "before": before,
        "after": table_facts(args.copy_dsn, args.schema),
        "index_state": state,
        "table_bytes": table_bytes,
        "index_bytes": index_bytes,
        "wal_bytes": int(wal_bytes),
        "stdout": result.stdout,
        "stderr": result.stderr,
        # NOTICE о памяти клиент библиотеки по умолчанию не печатает; отсутствие
        # строки фиксируется как есть, а не выдумывается.
        "maintenance_notice": "out of memory" in result.stderr or "maintenance_work_mem" in result.stderr,
    }
    write_work(args.work, "build.json", payload)
    print(json.dumps(payload, ensure_ascii=False, indent=2))


# --------------------------------------------------------------------------- #
# queries
# --------------------------------------------------------------------------- #


def exact_sql(schema, limit, with_collection=False):
    collection = " AND collection = :collection" if with_collection else ""
    return (
        "SELECT collection, root_id, path, ordinal, symbol_name, kind, line_start, line_end, "
        "1.0 - (embedding <=> :vector::text::vector) AS score, "
        "embedding <=> :vector::text::vector AS distance "
        f"FROM {schema}.serving_semantic "
        "WHERE snapshot_id = :snapshot AND model_id = :model AND dimension = :dimension"
        f"{collection} "
        "ORDER BY embedding <=> :vector::text::vector LIMIT "
        f"{limit}"
    )


def ann_sql(schema, dimension, limit, with_collection=False):
    collection = " AND collection = :collection" if with_collection else ""
    return (
        f"WITH candidates AS MATERIALIZED ("
        " SELECT collection, root_id, path, ordinal, symbol_name, kind, line_start, line_end,"
        f" embedding::vector({dimension}) <=> :vector::text::vector({dimension}) AS distance"
        f" FROM {schema}.serving_semantic"
        f" WHERE snapshot_id = :snapshot AND model_id = :model AND dimension = {dimension}"
        f"{collection}"
        f" ORDER BY embedding::vector({dimension}) <=> :vector::text::vector({dimension})"
        f" LIMIT {limit}"
        ") SELECT collection, root_id, path, ordinal, symbol_name, kind, line_start, line_end,"
        " 1.0 - distance AS score, distance FROM candidates ORDER BY distance + 0"
    )


def bind(sql, values):
    """Подставить проверенные значения вместо `:name` (тестовый/диагностический путь).

    `::type` — приведение, а не placeholder: отрицательный lookbehind не даёт
    заменить `:vector` внутри `::text::vector`.
    """
    for key, value in values.items():
        literal = "'" + str(value).replace("'", "''") + "'"
        sql = sql.replace(f":{key}::", f"{literal}::")
        sql = re.sub(rf"(?<!:):{re.escape(key)}\b", literal, sql)
    return sql


ANN_SETTINGS = "SET hnsw.ef_search = 100; SET hnsw.iterative_scan = relaxed_order; "


def run_query(dsn, sql):
    """Строки как `(key, distance)` плюс замер стены от отправки до получения строк."""
    rows, elapsed = timed(lambda: psql(dsn, sql))
    parsed = []
    for line in rows.strip().splitlines():
        if not line:
            continue
        fields = line.split("|")
        key = tuple(fields[:8])
        distance = float(fields[9])
        parsed.append((key, distance))
    return parsed, elapsed


def perturb_vector(vector_text):
    """Детерминированный сдвиг корпусного вектора: вторая половина набора запросов."""
    values = [float(part) for part in vector_text.strip().strip("[]").split(",") if part]
    shifted = [value * 0.98 + 0.01 * (index + 1) for index, value in enumerate(values)]
    return "[" + ",".join(f"{value:.6g}" for value in shifted) + "]"


def generated_embeddings(dimension, count, seed):
    """Запросы для размерности, которой нет в корпусе (срез другой D)."""
    import random

    rng = random.Random(f"hnsw-acceptance:{dimension}:{seed}")
    return [
        "[" + ",".join(f"{rng.uniform(-1.0, 1.0):.6g}" for _ in range(dimension)) + "]"
        for _ in range(count)
    ]


def query_embeddings_file(args, schema, dimension):
    """200 векторов: self-nearest половина + сдвинутая половина.

    Файл `--queries` — реальные поисковые запросы пилота; без него набор матрицы
    предварительный (`recall_is_final` = False), и отчёт это называет.
    """
    if args.queries:
        with open(args.queries) as handle:
            payload = json.load(handle)
        return payload["embeddings"], "file"
    half = max(1, args.query_count // 2)
    rows = psql(
        args.copy_dsn,
        f"SELECT embedding::text FROM {schema}.serving_semantic "
        f"WHERE snapshot_id = 'hnsw-slice-100' AND dimension = {dimension} "
        f"ORDER BY md5(path) LIMIT {half}",
    ).strip().splitlines()
    vectors = [row for row in rows if row]
    return vectors + [perturb_vector(vector) for vector in vectors], "corpus-self-nearest+perturbed"


def measure_plan(dsn, sql):
    """Unforced план ANN-запроса с теми же GUC, что ставит адаптер."""
    plan = psql(dsn, ANN_SETTINGS + "EXPLAIN (COSTS OFF) " + sql)
    return "hnsw" in plan.lower() and "index scan" in plan.lower()


def slice_specs(facts, alt_dimension):
    """Все срезы матрицы: 100/10/1/0.1%, другая модель, другая D, collection."""
    specs = {}
    for name in SLICES:
        specs[name] = {
            "snapshot": f"hnsw-slice-{name}",
            "model": facts["model"],
            "dimension": facts["dimension"],
            "collection": None,
        }
    specs["other-model"] = {
        "snapshot": "hnsw-slice-other-model",
        "model": "hnsw-alt-model",
        "dimension": facts["dimension"],
        "collection": None,
    }
    specs["collection"] = {
        "snapshot": "hnsw-slice-collection",
        "model": facts["model"],
        "dimension": facts["dimension"],
        "collection": "code",
    }
    if alt_dimension and alt_dimension != facts["dimension"]:
        specs["other-dim"] = {
            "snapshot": "hnsw-slice-other-dim",
            "model": "hnsw-alt-model",
            "dimension": alt_dimension,
            "collection": None,
        }
    return specs


def measure_slice(args, facts, spec, embeddings, limit):
    """Один срез: exact vs ANN по очереди, 1 warm-up + `passes` измеряемых проходов."""
    snapshot = spec["snapshot"]
    model = spec["model"]
    dimension = spec["dimension"]
    collection = spec["collection"]
    rows = int(
        psql_one(
            args.copy_dsn,
            f"SELECT count(*) FROM {args.schema}.serving_semantic "
            f"WHERE snapshot_id = '{snapshot}' AND dimension = {dimension}",
        )
    )
    if rows == 0:
        return {"rows": 0, "skipped": "empty slice"}, []
    exact_timings = []
    ann_timings = []
    recalls = []
    for vector in embeddings:
        values = {
            "vector": vector,
            "snapshot": snapshot,
            "model": model,
            "dimension": dimension,
        }
        if collection:
            values["collection"] = collection
        exact_text = bind(exact_sql(args.schema, limit, bool(collection)), values)
        ann_text = ANN_SETTINGS + bind(
            ann_sql(args.schema, dimension, limit, bool(collection)), values
        )
        exact_rows, exact_ms = run_query(args.copy_dsn, exact_text)
        ann_rows, ann_ms = run_query(args.copy_dsn, ann_text)
        exact_timings.append(exact_ms)
        ann_timings.append(ann_ms)
        recalls.append(recall_at_k(exact_rows, ann_rows, limit))
        # Один warm-up уже выполнен выше; измеряемые проходы чередуются exact/ANN.
        for _ in range(max(0, args.passes - 1)):
            exact_timings.append(run_query(args.copy_dsn, exact_text)[1])
            ann_timings.append(run_query(args.copy_dsn, ann_text)[1])
    usable = [value for value in recalls if value is not None]
    sample = {
        "vector": embeddings[0],
        "snapshot": snapshot,
        "model": model,
        "dimension": dimension,
    }
    if collection:
        sample["collection"] = collection
    metrics = {
        "rows": rows,
        "queries": len(embeddings),
        "recall_mean": statistics.fmean(usable) if usable else None,
        "recall_p05": nearest_rank(usable, 5) if usable else None,
        "recalls": recalls,
        "exact_p50_ms": nearest_rank(exact_timings, 50),
        "exact_p95_ms": nearest_rank(exact_timings, 95),
        "ann_p50_ms": nearest_rank(ann_timings, 50),
        "ann_p95_ms": nearest_rank(ann_timings, 95),
        "ann_plan_uses_hnsw": measure_plan(
            args.copy_dsn, bind(ann_sql(args.schema, dimension, limit, bool(collection)), sample)
        ),
    }
    return metrics, usable


def queries_command(args):
    refuse_live_target(args.schema)
    facts = table_facts(args.copy_dsn, args.schema)
    limit = args.limit
    embeddings, source = query_embeddings_file(args, args.schema, facts["dimension"])
    concurrency = [int(value) for value in args.concurrency.split(",")]
    load = read_work(args.work, "load.json")
    alt_dimension = (load or {}).get("alt_dimension") or args.alt_dimension

    per_slice = {}
    per_slice_recalls = {}
    for name, spec in slice_specs(facts, alt_dimension).items():
        slice_embeddings = embeddings
        if spec["dimension"] != facts["dimension"]:
            slice_embeddings = generated_embeddings(
                spec["dimension"], min(20, len(embeddings)), args.seed
            )
        metrics, recalls = measure_slice(args, facts, spec, slice_embeddings, limit)
        per_slice[name] = metrics
        per_slice_recalls[name] = recalls

    concurrency_metrics = {}
    for workers in concurrency:
        if workers <= 1:
            continue
        timings = []
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
            futures = []
            for vector in embeddings[: max(1, len(embeddings) // 4)]:
                values = {
                    "vector": vector,
                    "snapshot": "hnsw-slice-100",
                    "model": facts["model"],
                    "dimension": facts["dimension"],
                }
                futures.append(
                    pool.submit(
                        run_query,
                        args.copy_dsn,
                        ANN_SETTINGS + bind(ann_sql(args.schema, facts["dimension"], limit), values),
                    )
                )
            for future in concurrent.futures.as_completed(futures):
                timings.append(future.result()[1])
        concurrency_metrics[str(workers)] = {
            "ann_p50_ms": nearest_rank(timings, 50),
            "ann_p95_ms": nearest_rank(timings, 95),
        }

    payload = {
        "created_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "limit": limit,
        "embeddings": len(embeddings),
        "queries_source": source,
        # Финальный вердикт I8 требует половины реальных поисковых запросов пилота.
        "recall_is_final": source == "file",
        "slices": per_slice,
        "concurrency": concurrency_metrics,
        "recall_problems": recall_verdict(per_slice_recalls),
        "timing_problems": timing_verdict(per_slice),
    }
    write_work(args.work, "queries.json", payload)
    print(json.dumps(payload, ensure_ascii=False, indent=2))


# --------------------------------------------------------------------------- #
# publish
# --------------------------------------------------------------------------- #


def admin_migrate(args, mode):
    return run_binary(
        [
            args.binary,
            "search",
            "baseline",
            "admin",
            "migrate",
            "--baseline-config",
            args.baseline_config,
            "--source-dir",
            args.source_dir,
            "--semantic-hnsw",
            mode,
        ]
    )


def publish_batch(args, label, snapshot_id, parent, expected_state, mutated_files):
    catalog = require_index_state(args.copy_dsn, args.schema, expected_state, label)
    command = [
        args.binary,
        "search",
        "baseline",
        "publish",
        "--baseline-config",
        args.baseline_config,
        "--source-dir",
        args.source_dir,
        "--snapshot-id",
        snapshot_id,
        "--branch",
        "develop",
        "--allow-non-policy-branch",
    ]
    if parent:
        command += ["--parent-snapshot-id", parent]
    result = run_binary(command, timeout=7200)
    after = index_state(args.copy_dsn, args.schema)
    phases = parse_publish_phases(result.stderr)
    return {
        "label": label,
        "snapshot_id": snapshot_id,
        "parent": parent,
        "mutated_files": mutated_files,
        "catalog": catalog,
        "catalog_after": after,
        "catalog_matches": catalog == expected_state and after == expected_state,
        "returncode": result.returncode,
        "serving_ms": serving_phase_ms(phases),
        "total_ms": phases["total_ms"],
        "phases": phases["phases"],
        "stderr_tail": "\n".join(result.stderr.strip().splitlines()[-8:]),
    }


def mutate_one_percent(root, marker):
    """Изменить детерминированные 1% файлов проекта-копии (delta-батч)."""
    import zlib

    changed = 0
    for base, _, files in os.walk(root):
        for name in sorted(files):
            if not name.endswith(".bsl"):
                continue
            path = os.path.join(base, name)
            if zlib.crc32(path.encode()) % 100 != 0:
                continue
            with open(path, "a") as handle:
                handle.write(f"\n// hnsw-acceptance {marker}\n")
            changed += 1
    return changed


def publish_phase(args, phase, expected_state, batches):
    """full + delta 1% + republish, по `args.repeat` циклов.

    `catalog_matches` проверяется до и после каждого батча: батч, начавшийся
    не в том состоянии каталога, отмечается как недействительный.
    """
    previous = None
    for repeat in range(args.repeat):
        full_id = f"hnsw-{phase}-full-{repeat}"
        batches.append(
            publish_batch(args, f"{phase}-full-{repeat}", full_id, previous, expected_state, 0)
        )
        previous = full_id

        mutated = mutate_one_percent(args.source_dir, f"{phase}-{repeat}")
        delta_id = f"hnsw-{phase}-delta-{repeat}"
        batches.append(
            publish_batch(args, f"{phase}-delta-{repeat}", delta_id, previous, expected_state, mutated)
        )
        batches.append(
            publish_batch(args, f"{phase}-republish-{repeat}", delta_id, previous, expected_state, 0)
        )
        previous = delta_id


def publish_command(args):
    refuse_live_target(args.schema)
    before = table_facts(args.copy_dsn, args.schema)
    batches = []

    if admin_migrate(args, "on").returncode != 0:
        raise SystemExit("admin migrate --semantic-hnsw on failed")
    require_index_state(args.copy_dsn, args.schema, "index", "on")
    publish_phase(args, "with-index", "index", batches)

    if admin_migrate(args, "off").returncode != 0:
        raise SystemExit("admin migrate --semantic-hnsw off failed")
    require_index_state(args.copy_dsn, args.schema, "none", "off")
    publish_phase(args, "without-index", "none", batches)

    if admin_migrate(args, "on").returncode != 0:
        raise SystemExit("admin migrate --semantic-hnsw on (rebuild) failed")
    rebuilt = index_state(args.copy_dsn, args.schema)
    after = table_facts(args.copy_dsn, args.schema)

    payload = {
        "created_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "before": before,
        "after": after,
        "rows_preserved": before["rows"] <= after["rows"],
        "identity_preserved": before["model"] == after["model"]
        and before["dimension"] == after["dimension"],
        "rebuilt_index": rebuilt == "index",
        "batches": batches,
        "problems": publish_verdict(batches),
    }
    write_work(args.work, "publish.json", payload)
    print(json.dumps(payload, ensure_ascii=False, indent=2))


# --------------------------------------------------------------------------- #
# report
# --------------------------------------------------------------------------- #


def write_work(work, name, payload):
    os.makedirs(work, exist_ok=True)
    with open(os.path.join(work, name), "w") as handle:
        json.dump(payload, handle, ensure_ascii=False, indent=2)


def read_work(work, name):
    path = os.path.join(work, name)
    if not os.path.exists(path):
        return None
    with open(path) as handle:
        return json.load(handle)


def format_ms(value):
    if value is None:
        return "—"
    return f"{value:.0f}"


def report_completeness(load, build, queries, publish):
    """Что именно измерено; пустой список — матрица полная и финальная.

    Наличие файла ещё не измерение: усечённый или пустой JSON не должен превращаться в
    положительное решение, поэтому проверяются обязательные поля каждого раздела.
    """
    missing = []
    if load is None:
        missing.append("load.json")
    else:
        facts = load.get("facts") or {}
        for field in ("rows", "indexed_rows", "model", "dimension", "schema_version"):
            if field not in facts:
                missing.append(f"load.json lacks facts.{field}")
        if not load.get("corpus_sha256"):
            missing.append("load.json lacks corpus_sha256")
        if not load.get("server_at_copy"):
            missing.append("load.json lacks server_at_copy")
    if build is None:
        missing.append("build.json")
    else:
        if build.get("index_state") != "index":
            missing.append("build.json reports no valid managed index")
        if not isinstance(build.get("before"), dict) or not isinstance(build.get("after"), dict):
            missing.append("build.json lacks before/after facts")
        if build.get("index_bytes") is None:
            missing.append("build.json lacks index_bytes")
    if queries is None:
        missing.append("queries.json")
    if publish is None:
        missing.append("publish.json")
    measured_slices = [
        name for name, metrics in (queries or {}).get("slices", {}).items() if not metrics.get("skipped")
    ]
    measured_batches = list((publish or {}).get("batches", []))
    if queries is not None and not measured_slices:
        missing.append("no measured slice")
    if publish is not None and not measured_batches:
        missing.append("no measured publish batch")
    if queries is not None and not queries.get("recall_is_final"):
        missing.append(
            "recall is provisional (queries come from the corpus; pass --queries with the "
            "real pilot queries for a final I8 verdict)"
        )
    return missing


def render_report(work):
    load = read_work(work, "load.json")
    build = read_work(work, "build.json")
    queries = read_work(work, "queries.json")
    publish = read_work(work, "publish.json")
    incomplete = report_completeness(load, build, queries, publish)

    lines = ["# Приёмка HNSW для `serving_semantic`", ""]
    lines.append("Сырые измерения: `load.json`, `build.json`, `queries.json`, `publish.json` рядом.")
    lines.append("")
    if load:
        facts = load["facts"]
        lines += [
            "## Корпус",
            "",
            f"- копия: `{load['copy']}`, схема `{load['schema']}`;",
            f"- набор: {facts['rows']} строк, индексируемых (D={facts['dimension']}): "
            f"{facts['indexed_rows']}; модель `{facts['model']}`; версия схемы {facts['schema_version']};",
            f"- subset: {load['subset']}; seed: `{load['seed']}`;",
            f"- SHA-256 корпуса: `{load['corpus_sha256']}`;",
            f"- сервер: PostgreSQL {load['server_at_copy']['postgres']}, "
            f"pgvector {load['server_at_copy']['pgvector']}, "
            f"maintenance_work_mem={load['server_at_copy']['maintenance_work_mem']}, "
            f"max_parallel_maintenance_workers={load['server_at_copy']['max_parallel_maintenance_workers']}.",
            "",
        ]
    if build:
        lines += [
            "## Построение",
            "",
            f"- индекс: `{build['index_state']}`; таблица {build['table_bytes'] / 2**20:.1f} MiB, "
            f"индекс {build['index_bytes'] / 2**20:.1f} MiB;",
            f"- WAL: {build['wal_bytes'] / 2**20:.1f} MiB;",
            f"- NOTICE о памяти в stderr: {'да' if build['maintenance_notice'] else 'нет'};",
            "",
        ]
    if queries:
        lines += [
            "## Качество и время",
            "",
            f"- запросы: `{queries.get('queries_source', 'unknown')}`, финальный recall: "
            f"{'да' if queries.get('recall_is_final') else 'нет'};",
            "",
            "| срез | строк | recall mean | recall p05 | exact p50/p95, ms | ANN p50/p95, ms | HNSW в плане |",
            "|---|---|---|---|---|---|---|",
        ]
        for name, metrics in queries["slices"].items():
            if metrics.get("skipped"):
                lines.append(f"| {name} | 0 | — | — | — | — | — |")
                continue
            lines.append(
                f"| {name} | {metrics['rows']} | {metrics.get('recall_mean') or 0:.3f} | "
                f"{metrics.get('recall_p05') or 0:.3f} | "
                f"{format_ms(metrics['exact_p50_ms'])}/{format_ms(metrics['exact_p95_ms'])} | "
                f"{format_ms(metrics['ann_p50_ms'])}/{format_ms(metrics['ann_p95_ms'])} | "
                f"{'да' if metrics['ann_plan_uses_hnsw'] else 'нет'} |"
            )
        lines += ["", f"- проблема recall (I8): {queries['recall_problems'] or 'нет'};",
                  f"- проблема времени (I9): {queries['timing_problems'] or 'нет'}.", ""]
    if publish:
        lines += [
            "## Публикация и откат",
            "",
            "| батч | каталог до | serving, ms | совпал |",
            "|---|---|---|---|",
        ]
        for batch in publish["batches"]:
            lines.append(
                f"| {batch['label']} | {batch['catalog']} | "
                f"{format_ms(batch['serving_ms'])} | {'да' if batch['catalog_matches'] else 'нет'} |"
            )
        lines += [
            "",
            f"- строки сохранены: {'да' if publish['rows_preserved'] else 'нет'}; "
            f"identity сохранена: {'да' if publish['identity_preserved'] else 'нет'}; "
            f"индекс перестроен: {'да' if publish['rebuilt_index'] else 'нет'};",
            f"- проблема publish (I10): {publish['problems'] or 'нет'}.",
            "",
        ]
    problems = []
    if queries:
        problems += queries["recall_problems"] + queries["timing_problems"]
    if publish:
        problems += publish["problems"]

    lines.append("## Решение")
    lines.append("")
    if incomplete:
        lines.append(
            "Приёмка не завершена: " + "; ".join(incomplete) + ". Пороги I8–I10 не подтверждены, "
            "решение «включать» не принимается, пока прогон не выполнен целиком на копии."
        )
    elif problems:
        lines.append(
            "Порогов не достигнуто: включение не принимается, на схеме выполняется "
            "`admin migrate --semantic-hnsw off`; числа и причины — выше."
        )
    else:
        lines.append("Все пороги I8–I10 достигнуты: индекс можно включать на пилоте.")
    lines += [
        "",
        "Живые схемы `bsl_reference` и `bsl_niagara_ut` в этом прогоне не мутировались: "
        "все измерения — на отдельной копии.",
        "",
    ]
    return "\n".join(lines)


def report_command(args):
    if not os.path.isdir(args.work):
        raise SystemExit(f"no work directory {args.work}")
    text = render_report(args.work)
    os.makedirs(os.path.dirname(args.out) or ".", exist_ok=True)
    with open(args.out, "w") as handle:
        handle.write(text)
    for name in ("load.json", "build.json", "queries.json", "publish.json"):
        payload = read_work(args.work, name)
        if payload is None:
            continue
        with open(os.path.join(os.path.dirname(args.out), name), "w") as handle:
            json.dump(payload, handle, ensure_ascii=False, indent=2)
    print(text)


# --------------------------------------------------------------------------- #
# CLI
# --------------------------------------------------------------------------- #


def build_parser():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    subparsers = parser.add_subparsers(dest="command", required=True)

    load = subparsers.add_parser("load", help="copy the pilot schema and cut slices")
    load.add_argument("--source-dsn", required=True)
    load.add_argument("--copy-dsn", required=True)
    load.add_argument("--schema", default="bsl_search")
    load.add_argument("--subset", type=int, default=None, help="keep only N indexed rows (full when omitted)")
    load.add_argument("--seed", default="hnsw-acceptance")
    load.add_argument("--alt-dimension", type=int, default=64)
    load.add_argument("--work", required=True)
    load.set_defaults(func=load_command)

    build = subparsers.add_parser("build", help="admin migrate --semantic-hnsw on against the copy")
    build.add_argument("--copy-dsn", required=True)
    build.add_argument("--schema", default="bsl_search")
    build.add_argument("--binary", required=True)
    build.add_argument("--baseline-config", required=True)
    build.add_argument("--source-dir", default=".")
    build.add_argument("--work", required=True)
    build.set_defaults(func=build_command)

    queries = subparsers.add_parser("queries", help="exact/ANN latency and recall matrix")
    queries.add_argument("--copy-dsn", required=True)
    queries.add_argument("--schema", default="bsl_search")
    queries.add_argument("--queries", help="JSON with {'embeddings': ['[..]', ...]}")
    queries.add_argument("--query-count", type=int, default=DEFAULT_QUERIES)
    queries.add_argument("--alt-dimension", type=int, default=64)
    queries.add_argument("--limit", type=int, default=DEFAULT_LIMIT)
    queries.add_argument("--passes", type=int, default=DEFAULT_PASSES)
    queries.add_argument("--concurrency", default=",".join(str(value) for value in DEFAULT_CONCURRENCY))
    queries.add_argument("--work", required=True)
    queries.set_defaults(func=queries_command)

    publish = subparsers.add_parser("publish", help="publish with and without the index, then roll back")
    publish.add_argument("--copy-dsn", required=True)
    publish.add_argument("--schema", default="bsl_search")
    publish.add_argument("--binary", required=True)
    publish.add_argument("--baseline-config", required=True)
    publish.add_argument("--source-dir", default=".")
    publish.add_argument("--repeat", type=int, default=DEFAULT_PASSES)
    publish.add_argument("--work", required=True)
    publish.set_defaults(func=publish_command)

    report = subparsers.add_parser("report", help="render the acceptance markdown")
    report.add_argument("--work", required=True)
    report.add_argument("--out", default="reports/serving-semantic-hnsw/acceptance.md")
    report.set_defaults(func=report_command)

    return parser


def main(argv=None):
    parser = build_parser()
    args = parser.parse_args(argv)
    args.func(args)


if __name__ == "__main__":
    main()
