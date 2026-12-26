//! Throughput calibration of the OpenRouter embedding client.
//!
//! `cargo run --release -p rmc-engine-embeddings --example
//! openrouter_throughput -- [--workspace DIR] [--count N] [--lines L] [--offset
//! K] [--stride S] [--mode single|chunked|count-only] [--chunk C]`
//!
//! The corpus is deterministic: every `.rs` file under DIR (sorted paths, build
//! and VCS directories skipped) is cut into L-line slices, empty slices are
//! dropped, and the run takes every S-th slice starting at K, up to N texts.
//! Disjoint `--offset` values give disjoint texts.
//!
//! Modes:
//! - `single`: one `embed_documents_with_usage` call with every text.
//! - `chunked`: calls of C texts, each awaited before the next (the pre-v2
//!   cache behavior).
//! - `count-only`: token counting only; no provider call and no spend.
//!
//! The batch size and concurrency come from the usual
//! `RUST_CODE_MCP_OPENROUTER_*` environment overrides. `OPENROUTER_API_KEY`
//! must be set. One JSON line goes to stdout.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use rmc_engine_embeddings::{
    EmbeddingBackend, EmbeddingGenerator, EmbeddingProviderUsage, EmbeddingTokenCounter,
    openrouter_runtime_config,
};

const SKIPPED_DIRS: &[&str] = &["target", ".git", ".jj", ".direnv", "node_modules"];

fn voyage_benchmark_backend() -> Result<EmbeddingBackend, String> {
    EmbeddingBackend::from_identity(
        "emb;v=2;rt=openrouter;model=voyageai/voyage-code-4;dim=1024;max=32000;query=input-type:document:query",
    )
    .map(|mut b| {
        b.profile.tokenizer_model_id = Some(Arc::from("voyageai/voyage-code-4"));
        b
    })
    .map_err(|e| e.to_string())
}

struct Args {
    workspace: PathBuf,
    count: usize,
    lines: usize,
    offset: usize,
    stride: usize,
    mode: String,
    chunk: usize,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        workspace: PathBuf::from("."),
        count: 2_000,
        lines: 15,
        offset: 0,
        stride: 1,
        mode: "single".to_string(),
        chunk: 512,
    };
    let mut raw = std::env::args().skip(1);
    while let Some(flag) = raw.next() {
        let value = raw.next().ok_or(format!("missing value for {flag}"))?;
        let number = || value.parse::<usize>().map_err(|e| format!("{flag}: {e}"));
        match flag.as_str() {
            "--workspace" => args.workspace = PathBuf::from(&value),
            "--count" => args.count = number()?,
            "--lines" => args.lines = number()?.max(1),
            "--offset" => args.offset = number()?,
            "--stride" => args.stride = number()?.max(1),
            "--chunk" => args.chunk = number()?.max(1),
            "--mode" => args.mode = value,
            _ => return Err(format!("unknown flag {flag}")),
        }
    }
    Ok(args)
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.is_dir() {
            if !SKIPPED_DIRS.contains(&name) {
                rust_files(&path, out)?;
            }
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
    Ok(())
}

fn corpus(args: &Args) -> std::io::Result<Vec<String>> {
    let mut files = Vec::new();
    rust_files(&args.workspace, &mut files)?;
    files.sort();
    let mut slices = Vec::new();
    for file in files {
        let Ok(source) = std::fs::read_to_string(&file) else {
            continue;
        };
        let lines: Vec<&str> = source.lines().collect();
        for slice in lines.chunks(args.lines) {
            let text = slice.join("\n");
            if !text.trim().is_empty() {
                slices.push(text);
            }
        }
    }
    let texts = slices
        .into_iter()
        .skip(args.offset)
        .step_by(args.stride)
        .take(args.count)
        .collect();
    Ok(texts)
}

async fn embed(
    generator: &EmbeddingGenerator,
    texts: Vec<String>,
    args: &Args,
) -> Result<(usize, EmbeddingProviderUsage), Box<dyn std::error::Error>> {
    let groups: Vec<Vec<String>> = if args.mode == "chunked" {
        texts.chunks(args.chunk).map(<[String]>::to_vec).collect()
    } else {
        vec![texts]
    };
    let mut usage = EmbeddingProviderUsage::default();
    for group in &groups {
        let run = generator.embed_documents_with_usage(group.clone()).await?;
        if let Some(call_usage) = run.provider_usage.as_ref() {
            usage.merge(call_usage);
        }
    }
    Ok((groups.len(), usage))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_args()?;
    let texts = corpus(&args)?;
    let backend = voyage_benchmark_backend()?;
    let config = openrouter_runtime_config();
    let counter = EmbeddingTokenCounter::from_backend(&backend)?;
    let count_start = Instant::now();
    let lengths = counter.count_batch(&texts)?;
    let count_secs = count_start.elapsed().as_secs_f64();
    let counted: usize = lengths.iter().map(|len| len.capped_tokens).sum();
    let mut report = serde_json::json!({
        "mode": args.mode,
        "texts": texts.len(),
        "lines_per_text": args.lines,
        "offset": args.offset,
        "stride": args.stride,
        "max_batch_inputs": config.max_batch_inputs,
        "concurrency": config.concurrency,
        "token_count_mode": format!("{:?}", counter.mode()),
        "token_count_secs": count_secs,
        "counted_tokens": counted,
    });
    if args.mode != "count-only" {
        let generator = EmbeddingGenerator::with_backend(backend)?;
        let start = Instant::now();
        let (calls, usage) = embed(&generator, texts, &args).await?;
        report["calls"] = calls.into();
        report["wall_secs"] = start.elapsed().as_secs_f64().into();
        report["request_count"] = usage.request_count.into();
        report["input_count"] = usage.input_count.into();
        report["estimated_tokens"] = usage.estimated_tokens.into();
        report["prompt_tokens"] = usage.prompt_tokens.into();
        report["cost"] = usage.cost.into();
    }
    println!("{report}");
    Ok(())
}
