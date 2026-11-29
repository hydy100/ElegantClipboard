//! Reproducible component benchmarks, not end-to-end desktop performance claims.
//! cargo test --release --lib --offline perf_tauri_components -- --ignored --nocapture --test-threads=1
use crate::{
    clipboard::{image_capture::CapturedImage, source_app},
    database::{ClipboardRepository, Database, QueryOptions},
};
use clipboard_rs::common::{RustImage, RustImageData};
use std::{
    hint::black_box,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

fn measure(mut work: impl FnMut(), samples: usize) -> serde_json::Value {
    work(); // warm-up, excluded
    let mut times: Vec<f64> = (0..samples)
        .map(|_| {
            let start = Instant::now();
            work();
            start.elapsed().as_secs_f64() * 1000.0
        })
        .collect();
    times.sort_by(f64::total_cmp);
    serde_json::json!({"median_ms": times[times.len()/2], "p95_ms": times[(times.len()*95/100).min(times.len()-1)], "samples": samples})
}

#[test]
#[ignore = "component benchmark; writes only disposable fixtures"]
fn perf_tauri_components() {
    let dir = std::env::temp_dir().join(format!("elegant-perf-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = Database::new(dir.join("clipboard.db")).unwrap();
    db.write_connection().lock().execute_batch(
        "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<10000)
         INSERT INTO clipboard_items(content_type,text_content,preview,content_hash,semantic_hash,sort_order,is_pinned)
         SELECT 'text', printf('body %06d',x), printf('%0200d',x), printf('h%d',x), printf('s%d',x),x,x%1000=0 FROM n;"
    ).unwrap();
    let repo = ClipboardRepository::new(&db);
    let list = |limit| {
        repo.list(QueryOptions {
            limit,
            ..QueryOptions::default()
        })
        .unwrap()
    };
    let full_bytes = serde_json::to_vec(&list(None)).unwrap().len();
    let page_bytes = serde_json::to_vec(&list(Some(200))).unwrap().len();
    let before = measure(
        || {
            black_box(serde_json::to_vec(&list(None)).unwrap());
        },
        25,
    );
    let after = measure(
        || {
            black_box(serde_json::to_vec(&list(Some(200))).unwrap());
        },
        25,
    );
    println!(
        "PERF {}",
        serde_json::json!({"component":"list_query_and_json", "before":before,"after":after,"before_bytes":full_bytes,"after_bytes":page_bytes,"rows":10000,"first_page":200})
    );
    // Verify that paging preserves pinned/order semantics across all boundaries.
    let expected: Vec<_> = list(None).into_iter().map(|i| i.id).collect();
    let mut actual = Vec::new();
    for offset in (0..10000).step_by(200) {
        actual.extend(
            repo.list(QueryOptions {
                limit: Some(200),
                offset: Some(offset),
                ..QueryOptions::default()
            })
            .unwrap()
            .into_iter()
            .map(|i| i.id),
        );
    }
    assert_eq!(actual, expected);

    // Same encoder and pixels: only ownership transfer/dimension handling differ.
    let mut seed = 7_u32;
    let pixels: Vec<u8> = (0..1024 * 1024 * 4)
        .map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 24) as u8
        })
        .collect();
    let image = RustImageData::from_dynamic_image(image::DynamicImage::ImageRgba8(
        image::RgbaImage::from_raw(1024, 1024, pixels).unwrap(),
    ));
    let sample = image.to_png().unwrap();
    let png_bytes = sample.get_bytes().len();
    let before = measure(
        || {
            let encoded = image.to_png().unwrap();
            let data = encoded.get_bytes().to_vec();
            black_box(
                image::ImageReader::new(std::io::Cursor::new(&data))
                    .with_guessed_format()
                    .unwrap()
                    .into_dimensions()
                    .unwrap(),
            );
            black_box(blake3::hash(&data));
            std::fs::write(dir.join("image.png"), &data).unwrap();
        },
        9,
    );
    let after = measure(
        || {
            let data = CapturedImage::encode(&image).unwrap();
            black_box(data.dimensions);
            black_box(blake3::hash(&data));
            std::fs::write(dir.join("image.png"), &data).unwrap();
        },
        9,
    );
    println!(
        "PERF {}",
        serde_json::json!({"component":"image_encode_hash_write","before":before,"after":after,"eliminated_png_copy_bytes":png_bytes})
    );

    let exe = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let before = measure(
        || {
            black_box(source_app::uncached_source_metadata(&exe));
        },
        101,
    );
    let after = measure(
        || {
            black_box(source_app::resolve_source_metadata(&exe));
        },
        101,
    );
    println!(
        "PERF {}",
        serde_json::json!({"component":"source_metadata_warm","before":before,"after":after})
    );

    tauri::async_runtime::block_on(async {
        struct Payload(Arc<AtomicUsize>);
        impl Payload {
            fn new(count: &Arc<AtomicUsize>) -> Self {
                count.fetch_add(1, Ordering::Relaxed);
                Self(count.clone())
            }
        }
        impl Drop for Payload {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        let old_count = Arc::new(AtomicUsize::new(0));
        let mut old = Vec::new();
        for _ in 0..1000 {
            let payload = Payload::new(&old_count);
            old.push(tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_secs(15)).await;
                black_box(payload);
            }));
        }
        let task = super::deferred_task::DeferredTask::default();
        let new_count = Arc::new(AtomicUsize::new(0));
        for _ in 0..1000 {
            let payload = Payload::new(&new_count);
            task.replace(move |_| async move {
                tokio::time::sleep(Duration::from_secs(15)).await;
                black_box(payload);
            });
        }
        // Cancellation is cooperative; measure retained payloads after executor cleanup, not a claimed peak RSS.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let before = old_count.load(Ordering::Relaxed);
        let after = new_count.load(Ordering::Relaxed);
        assert_eq!((before, after), (1000, 1));
        println!(
            "PERF {}",
            serde_json::json!({"component":"preview_pending_payloads_after_burst","before":before,"after":after,"requests":1000})
        );
        task.cancel();
        for handle in old {
            handle.abort();
        }
    });

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let delay = |offload: bool| {
        runtime.block_on(async {
            let start = Instant::now();
            let timer = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(5)).await;
                start.elapsed().as_secs_f64() * 1000.0
            });
            let save = |_| {
                std::thread::sleep(Duration::from_millis(30));
                Ok(String::new())
            };
            if offload {
                super::ocr::capture_and_save(|| Ok(Vec::new()), save)
                    .await
                    .unwrap();
            } else {
                let bytes = tauri::async_runtime::spawn_blocking(|| Ok::<_, String>(Vec::new()))
                    .await
                    .unwrap()
                    .unwrap();
                save(bytes).unwrap();
            }
            timer.await.unwrap()
        })
    };
    let mut before: Vec<_> = (0..15).map(|_| delay(false)).collect();
    let mut after: Vec<_> = (0..15).map(|_| delay(true)).collect();
    before.sort_by(f64::total_cmp);
    after.sort_by(f64::total_cmp);
    println!(
        "PERF {}",
        serde_json::json!({"component":"ocr_reactor_timer_controlled_30ms_save","before_median_ms":before[7],"after_median_ms":after[7],"timer_target_ms":5,"note":"controlled blocking save; not a disk-throughput or screenshot-speed claim"})
    );
    drop(repo);
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn screenshot_capture_and_save_both_run_off_the_async_worker_and_propagate_errors() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let caller = std::thread::current().id();
    rt.block_on(async {
        assert_eq!(
            super::ocr::capture_and_save(
                move || {
                    assert_ne!(std::thread::current().id(), caller);
                    Ok(vec![1, 2, 3])
                },
                move |data| {
                    assert_ne!(std::thread::current().id(), caller);
                    assert_eq!(data, [1, 2, 3]);
                    Ok("fixture.bmp".into())
                }
            )
            .await
            .unwrap(),
            "fixture.bmp"
        );
        assert_eq!(
            super::ocr::capture_and_save(
                || Err("capture failed".into()),
                |_| panic!("must not save")
            )
            .await
            .unwrap_err(),
            "capture failed"
        );
        assert_eq!(
            super::ocr::capture_and_save(|| Ok(vec![]), |_| Err("save failed".into()))
                .await
                .unwrap_err(),
            "save failed"
        );
    });
}
