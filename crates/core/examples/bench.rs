//! Streams big results through the same path the app reads them and reports
//! how fast. `cargo run --release -p yadbc-core --example bench [rows]`; set
//! YADBC_TEST_PG to a Postgres URL to include Postgres, YADBC_TEST_MYSQL to a
//! `mysql://` URL for MySQL.

use std::time::Instant;

use yadbc_core::{Event, Session};

/// Mixed columns, like a real table: ints, text of varied length, a timestamp,
/// a numeric, a boolean, and some NULLs.
const PG_SQL: &str = "select g as id, 'customer ' || g as name, md5(g::text) as hash,
    now() - g * interval '1 minute' as created, (g * 1.25)::numeric(12, 2) as total,
    g % 3 = 0 as flag, case when g % 5 = 0 then null else g % 97 end as maybe
  from generate_series(1, {N}) g";

const SQLITE_SQL: &str = "with recursive g(n) as (select 1 union all select n + 1 from g where n < {N})
  select n as id, 'customer ' || n as name, hex(randomblob(16)) as hash,
    datetime('now', '-' || n || ' minutes') as created, n * 1.25 as total,
    n % 3 = 0 as flag, case when n % 5 = 0 then null else n % 97 end as maybe
  from g";

const MYSQL_SQL: &str = "set cte_max_recursion_depth = {N};
  with recursive g(n) as (select 1 union all select n + 1 from g where n < {N})
  select n as id, concat('customer ', n) as name, md5(n) as hash,
    now() - interval n minute as created, cast(n * 1.25 as decimal(12, 2)) as total,
    n % 3 = 0 as flag, if(n % 5 = 0, null, n % 97) as maybe
  from g";

fn rss_mb() -> u64 {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    statm.split_whitespace().nth(1).and_then(|p| p.parse::<u64>().ok()).unwrap_or(0) * 4096 / 1_048_576
}

fn run(label: &str, session: &Session, sql: &str) {
    let rss_before = rss_mb();
    let start = Instant::now();
    let query = session.query(sql.to_string());
    let (mut rs, mut first, mut chunks) = (None, None, 0);
    while let Ok(ev) = query.events.recv_blocking() {
        match ev {
            Event::Columns(empty) => rs = Some(empty),
            Event::Rows(chunk) => {
                first.get_or_insert_with(|| start.elapsed());
                chunks += 1;
                rs.as_mut().unwrap().append(chunk);
            }
            Event::Done { .. } => {}
            Event::Error { message, .. } => panic!("{label}: {message}"),
            Event::TimedOut { .. } | Event::Canceled => panic!("{label}: stopped"),
        }
    }
    let total = start.elapsed();
    let rs = rs.unwrap();
    println!(
        "{label:>8}: {:>9} rows · first rows {:>6.1} ms · total {:>7.0} ms · {:>9.0} rows/s · {chunks} chunks · cells {} MB · RSS +{} MB",
        rs.rows(),
        first.unwrap_or_default().as_secs_f64() * 1e3,
        total.as_secs_f64() * 1e3,
        rs.rows() as f64 / total.as_secs_f64(),
        rs.heap_bytes() / 1_048_576,
        rss_mb().saturating_sub(rss_before),
    );
    // One match in the last row, and one in every row.
    for text in [format!("customer {}", rs.rows()), "CUSTOMER".into()] {
        let needle = yadbc_core::find::Needle::new(&text).unwrap();
        let (start, mut hits) = (Instant::now(), 0);
        rs.chunks().iter().for_each(|c| c.find(&needle, |_, _| hits += 1));
        println!("{label:>8}: search {hits:>9} matches · {:>7.1} ms", start.elapsed().as_secs_f64() * 1e3);
    }
}

fn main() {
    let n: usize = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(1_000_000);
    let dir = std::env::temp_dir().join(format!("yadbc-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bench.db");
    std::fs::File::create(&path).unwrap();
    let sqlite = Session::Sqlite(yadbc_core::Sqlite::new(path.to_string_lossy()));
    run("sqlite", &sqlite, &SQLITE_SQL.replace("{N}", &n.to_string()));
    if let Ok(url) = std::env::var("YADBC_TEST_PG") {
        let pg = Session::Pg(tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(yadbc_core::Pg::connect_url(&url)).unwrap());
        run("postgres", &pg, &PG_SQL.replace("{N}", &n.to_string()));
    }
    if let Ok(url) = std::env::var("YADBC_TEST_MYSQL") {
        let my = Session::Mysql(tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(yadbc_core::Mysql::connect_url(&url)).unwrap());
        run("mysql", &my, &MYSQL_SQL.replace("{N}", &n.to_string()));
    }
    let _ = std::fs::remove_dir_all(dir);
}
