use bytes::Bytes;
use colander_cache::fifo::FifoCache;
use colander_cache::lru::LruCache;
use colander_cache::sieve::SieveCache;
use colander_cache::traits::{CachePolicy, CachedResponse};
use criterion::{
    criterion_group, criterion_main, measurement::WallTime, BatchSize, BenchmarkGroup, Criterion,
    Throughput,
};
use rand::{rngs::StdRng, SeedableRng};
use rand_distr::{Distribution, Zipf};
use std::hint::black_box;
use std::time::{Duration, Instant};

const CAPACITY: usize = 1_024;
const TRACE_LEN: usize = 8_192;

fn bench_policy<T: CachePolicy>(
    group: &mut BenchmarkGroup<'_, WallTime>,
    name: &str,
    build: fn(usize) -> T,
    keys: &[String],
    trace: &[usize],
    value: &CachedResponse,
) {
    group.bench_function(name, |b| {
        b.iter_batched_ref(
            || {
                let mut cache = build(CAPACITY);
                for key in &keys[..CAPACITY] {
                    cache.insert(key.clone(), value.clone());
                }
                cache
            },
            |cache| {
                for &index in trace {
                    let key = &keys[index];
                    if cache.get(key).is_none() {
                        cache.insert(key.clone(), value.clone());
                    }
                }
                black_box(cache.stats())
            },
            BatchSize::LargeInput,
        )
    });
}

fn cache_policies(c: &mut Criterion) {
    let keys: Vec<_> = (0..CAPACITY + TRACE_LEN)
        .map(|id| format!("item/{id}"))
        .collect();
    let value = CachedResponse {
        status: 200,
        headers: Vec::new(),
        body: Bytes::from_static(&[0; 256]),
        inserted_at: Instant::now(),
        ttl: Duration::MAX,
    };
    let mut rng = StdRng::seed_from_u64(42);
    let zipf = Zipf::new((4 * CAPACITY) as u64, 1.1).unwrap();
    let traces: [(&str, Vec<usize>); 3] = [
        ("hot_hits", (0..TRACE_LEN).map(|i| i % 64).collect()),
        (
            "sequential_misses",
            (CAPACITY..CAPACITY + TRACE_LEN).collect(),
        ),
        (
            "zipf",
            (0..TRACE_LEN)
                .map(|_| zipf.sample(&mut rng) as usize - 1)
                .collect(),
        ),
    ];

    for (workload, trace) in traces {
        let mut group = c.benchmark_group(workload);
        group.throughput(Throughput::Elements(trace.len() as u64));
        bench_policy(&mut group, "SIEVE", SieveCache::new, &keys, &trace, &value);
        bench_policy(&mut group, "LRU", LruCache::new, &keys, &trace, &value);
        bench_policy(&mut group, "FIFO", FifoCache::new, &keys, &trace, &value);
        group.finish();
    }
}

criterion_group!(benches, cache_policies);
criterion_main!(benches);
