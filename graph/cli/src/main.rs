//! `tursograph`: standalone Cypher CLI for Turso (mirrors `postgres/cli`).

use std::io::{self, BufRead, Write};
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use turso_core::{
    ConnectOpts, Database, DatabaseOpts, MemoryIO, OpenFlags, OpenOptions, PlatformIO, SessionRole,
    Value, IO,
};
use turso_graph_frontend::{open_database_with_io, GraphConnection};
use turso_sqlite::SqliteDialect;

#[derive(Debug, Parser)]
#[command(name = "tursograph", about = "Turso Cypher graph CLI")]
struct Args {
    /// Path to database file (defaults to `:memory:`).
    #[arg(default_value = ":memory:")]
    path: String,

    /// Attach to an existing SQLite-dialect database instead of opening with GraphDialect.
    #[arg(long)]
    attach: bool,

    /// With `--attach`, infer the graph live from SQLite tables/FKs without writing catalog tables.
    #[arg(long)]
    ephemeral: bool,

    /// Active graph name (created automatically in native mode when missing).
    #[arg(short = 'g', long, default_value = "default")]
    graph: String,

    /// Execute one Cypher statement and exit.
    #[arg(short = 'c', long)]
    command: Option<String>,

    /// Print EXPLAIN QUERY PLAN in JSON format for `-c`.
    #[arg(long)]
    explain_json: bool,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let io: Arc<dyn IO> = if args.path == ":memory:" {
        Arc::new(MemoryIO::new())
    } else {
        Arc::new(PlatformIO::new().context("failed to initialize platform IO")?)
    };

    let (conn, _db_guard) = if args.attach {
        let db = Database::open(
            io,
            &args.path,
            OpenOptions::new(Arc::new(SqliteDialect)).db_opts(DatabaseOpts::new()),
        )?;
        let raw = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        let graph_conn = if args.ephemeral {
            GraphConnection::attach_ephemeral(raw, &args.graph)?
        } else {
            GraphConnection::attach(raw)?
        };
        (graph_conn, db)
    } else {
        let db = open_database_with_io(io, &args.path, OpenFlags::default(), DatabaseOpts::new())?;
        let graph_conn = GraphConnection::connect(&db)?;
        if graph_conn
            .graphs()?
            .iter()
            .all(|g| !g.name.eq_ignore_ascii_case(&args.graph))
        {
            graph_conn.create_owned_graph(&args.graph, false)?;
        }
        (graph_conn, db)
    };

    let mut active_graph = args.graph;
    if let Some(cmd) = args.command {
        if args.explain_json {
            let rows = conn.explain_cypher(&active_graph, &cmd, true)?;
            print_rows(&rows);
        } else {
            let rows = conn.execute_cypher(&active_graph, &cmd)?;
            print_rows(&rows);
        }
        return Ok(());
    }

    run_repl(&conn, &mut active_graph)
}

fn run_repl(conn: &GraphConnection, active_graph: &mut String) -> Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    writeln!(
        stdout,
        "tursograph ({:?}) — graph `{active_graph}`. Type `.help` or `.quit`.",
        conn.host_mode()
    )?;

    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == ".quit" || trimmed == ".exit" {
            break;
        }
        if trimmed == ".help" {
            writeln!(stdout, ".graphs              list visible graphs")?;
            writeln!(stdout, ".graph <name>        switch or create active graph")?;
            writeln!(stdout, ".sql <stmt>          run raw SQLite SQL")?;
            writeln!(stdout, ".explain <cypher>    EXPLAIN QUERY PLAN (text)")?;
            writeln!(stdout, ".explain-json <q>    EXPLAIN QUERY PLAN (JSON)")?;
            writeln!(stdout, ".quit                exit")?;
            continue;
        }
        if trimmed == ".graphs" {
            for graph in conn.graphs()? {
                writeln!(
                    stdout,
                    "{} (id={}, gen={}, owned={}, sources={})",
                    graph.name,
                    graph.id.get(),
                    graph.generation,
                    graph.owned,
                    graph.sources.len()
                )?;
            }
            continue;
        }
        if let Some(name) = trimmed.strip_prefix(".graph ") {
            let target = name.trim();
            if !target.is_empty() {
                if conn
                    .graphs()?
                    .iter()
                    .all(|g| !g.name.eq_ignore_ascii_case(target))
                {
                    conn.create_owned_graph(target, false)?;
                }
                target.clone_into(active_graph);
                writeln!(stdout, "active graph: {active_graph}")?;
            }
            continue;
        }
        if let Some(sql) = trimmed.strip_prefix(".sql ") {
            match conn
                .prepare_sqlite(sql)
                .and_then(|mut s| s.run_collect_rows())
            {
                Ok(rows) => print_rows(&rows),
                Err(err) => writeln!(stdout, "error: {err}")?,
            }
            continue;
        }
        if let Some(q) = trimmed.strip_prefix(".explain-json ") {
            match conn.explain_cypher(active_graph, q, true) {
                Ok(rows) => print_rows(&rows),
                Err(err) => writeln!(stdout, "error: {err}")?,
            }
            continue;
        }
        if let Some(q) = trimmed.strip_prefix(".explain ") {
            match conn.explain_cypher(active_graph, q, false) {
                Ok(rows) => print_rows(&rows),
                Err(err) => writeln!(stdout, "error: {err}")?,
            }
            continue;
        }
        match conn.execute_cypher(active_graph, trimmed) {
            Ok(rows) => print_rows(&rows),
            Err(err) => writeln!(stdout, "error: {err}")?,
        }
    }
    Ok(())
}

fn print_rows(rows: &[Vec<Value>]) {
    for row in rows {
        let cells = row.iter().map(ToString::to_string).collect::<Vec<_>>();
        println!("{}", cells.join(" | "));
    }
}
