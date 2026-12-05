//! 可选沙盒基准，测量和搜索窗口相同的 SQLite 查询入口。

use std::{
    thread,
    time::{Duration, Instant},
};

use floatpaste_core::{
    domain::clip_item::SearchQuery, repository::sqlite_repository::SqliteRepository,
    services::normalize_service::NormalizeService,
};

use super::{build_query, TempDirGuard, INPUT_DEBOUNCE_MS};

const SAMPLES: usize = 21;

fn report(rows: usize, label: &str, mut samples: Vec<Duration>) {
    samples.sort_unstable();
    let p95 = (samples.len() * 95).div_ceil(100) - 1;
    let ms = |sample: Duration| sample.as_secs_f64() * 1_000.0;
    println!(
        "search_benchmark rows={rows} case={label} n={} p50_ms={:.2} p95_ms={:.2} max_ms={:.2}",
        samples.len(),
        ms(samples[samples.len() / 2]),
        ms(samples[p95]),
        ms(*samples.last().unwrap()),
    );
}

fn measure_case(repository: &SqliteRepository, query: &SearchQuery) -> Duration {
    let start = Instant::now();
    let result = repository.search(query.clone()).unwrap();
    let elapsed = start.elapsed();
    assert!(!result.items.is_empty(), "基准查询须返回合成条目");
    elapsed
}

#[test]
#[ignore = "按需测量 1,000 与 10,000 条合成历史"]
fn measure_search_repository() {
    let temp_data = TempDirGuard::new("floatpaste-search-load");

    for rows in [1_000, 10_000] {
        let repository = SqliteRepository::new(&temp_data.0.join(format!("{rows}.db"))).unwrap();
        for index in 0..rows {
            let text = if index % 5 == 0 {
                format!("https://example.test/archive/{index:05}")
            } else {
                format!(
                    "归档 案例 project-{index:05} 批次{}\n记录正文 中文搜索样例",
                    index % 52
                )
            };
            let item = NormalizeService::normalize_text(&text, None).unwrap();
            let id = repository.save_text_item(&item).unwrap().id;
            if index % 10 == 0 {
                repository.set_favorited(&id, true).unwrap();
            }
        }

        let recent = build_query("", 0, 0, &[], 0, false);
        assert_eq!(
            repository.search(recent.clone()).unwrap().total as usize,
            rows
        );
        let broad = build_query("归档", 0, 0, &[], 0, false);
        let link_favorite = build_query("", 2, 2, &[], 0, true);
        let page = build_query("归档", 0, 0, &[], rows as u32 / 2, false);
        for (label, search) in [
            ("recent", &recent),
            ("keyword-broad", &broad),
            ("favorite-links", &link_favorite),
            ("keyword-deep-page", &page),
        ] {
            measure_case(&repository, search); // 预热后记录。
            let samples = (0..SAMPLES)
                .map(|_| measure_case(&repository, search))
                .collect();
            report(rows, label, samples);
        }

        let (paced, overlapping) = thread::scope(|scope| {
            let mut pending = Vec::new();
            let mut overlapping = 0;
            let repository = &repository;
            for keyword in ["归", "归档", "归档 案例"]
                .into_iter()
                .cycle()
                .take(SAMPLES)
            {
                let query = build_query(keyword, 0, 0, &[], 0, false);
                if pending
                    .iter()
                    .any(|task: &thread::ScopedJoinHandle<'_, Duration>| !task.is_finished())
                {
                    overlapping += 1;
                }
                let start = Instant::now();
                pending.push(scope.spawn(move || {
                    measure_case(repository, &query);
                    start.elapsed()
                }));
                if let Some(remaining) =
                    Duration::from_millis(INPUT_DEBOUNCE_MS).checked_sub(start.elapsed())
                {
                    thread::sleep(remaining);
                }
            }
            let samples = pending
                .into_iter()
                .map(|task| task.join().unwrap())
                .collect();
            (samples, overlapping)
        });
        report(rows, "keyword-paced-200ms", paced);
        println!("search_benchmark rows={rows} overlapping_launches={overlapping}");
    }
    println!("search_benchmark complete");
}
