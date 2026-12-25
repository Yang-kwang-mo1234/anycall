//! Hy-MT2-1.8B (Tencent, GGUF Q4_K_M)을 llama.cpp로 돌려 영어·일본어를 한국어로 번역한다.
//!
//! 디코더만 있는 LLM이라 모델 카드의 번역 프롬프트를 채팅 형식으로 넣고, 답을 그리디로 생성한다.
//! 자막은 같은 원문에 같은 번역이 나와야 해서 샘플링(temperature)은 쓰지 않는다.

use crate::Lang;
use llama_cpp_2::context::params::LlamaContextParams;
use llama_cpp_2::context::LlamaContext;
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::params::LlamaModelParams;
use llama_cpp_2::model::LlamaModel;
use llama_cpp_2::token::LlamaToken;
use llama_cpp_2::sampling::LlamaSampler;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

pub const MODEL_FILE: &str = "models/Hy-MT2-1.8B-GGUF/Hy-MT2-1.8B-Q4_K_M.gguf";

/// 원문 + 프롬프트 + 번역이 들어갈 문맥 길이. 자막 구간은 길어야 몇십 단어다.
const N_CTX: u32 = 1024;
/// 번역문 최대 토큰 수(이전 NLLB 설정과 같다).
const MAX_NEW_TOKENS: usize = 128;
/// 모델 카드 권장값(1.8B): repetition_penalty 1.05.
const REPEAT_PENALTY: f32 = 1.05;

pub struct Translator {
    /// 번역기는 프로세스에 하나만 만들고 끝까지 쓰므로 모델을 'static으로 둔다(문맥이 모델을 빌린다).
    model: &'static LlamaModel,
    /// 문맥은 한 번 만들어 다시 쓴다. 번역은 한 번에 하나씩 한다.
    cache: Mutex<Option<Cached>>,
    threads: i32,
}

/// 다시 쓰는 문맥과 그 KV 캐시에 들어 있는 토큰(위치 0부터 차례로)
struct Cached {
    ctx: LlamaContext<'static>,
    kept: Vec<LlamaToken>,
}

/// llama.cpp 백엔드는 프로세스에 하나만 만들 수 있다.
fn backend() -> Result<&'static LlamaBackend, String> {
    static BACKEND: OnceLock<Result<LlamaBackend, String>> = OnceLock::new();
    BACKEND
        .get_or_init(|| {
            let mut b = LlamaBackend::init().map_err(|e| format!("llama.cpp 초기화 실패: {e}"))?;
            if std::env::var_os("ANYCALL_LLAMA_LOG").is_none() {
                b.void_logs();
            }
            Ok(b)
        })
        .as_ref()
        .map_err(Clone::clone)
}

impl Translator {
    pub fn load() -> Result<Self, String> {
        if !Path::new(MODEL_FILE).is_file() {
            return Err(format!("번역 모델 파일이 없습니다: {MODEL_FILE}"));
        }
        // GPU 빌드(gpu 기능)는 모델을 GPU에 올린다. ANYCALL_LLM_GPU=0이면 CPU로 돌린다.
        let mut params = LlamaModelParams::default();
        if std::env::var("ANYCALL_LLM_GPU").is_ok_and(|v| v == "0") {
            params = params.with_n_gpu_layers(0);
        }
        let model = LlamaModel::load_from_file(backend()?, MODEL_FILE, &params)
            .map_err(|e| format!("번역 모델을 불러오지 못했습니다: {e}"))?;
        let t = Self { model: Box::leak(Box::new(model)), cache: Mutex::new(None), threads: thread_count() };
        // 문맥을 미리 만들고 프롬프트 앞부분(지시문)을 계산해 둔다. 첫 번역이 그만큼 빨라진다.
        let mut cache = t.cache.lock().unwrap();
        let c = cache.insert(t.new_context()?);
        let head = t.model.vocab().tokenize(PROMPT_HEAD.as_bytes(), false, true);
        t.feed(c, &head)?;
        drop(cache);
        Ok(t)
    }

    fn new_context(&self) -> Result<Cached, String> {
        let params = LlamaContextParams::default()
            .with_n_ctx(NonZeroU32::new(N_CTX))
            .with_n_batch(N_CTX)
            .with_n_threads(self.threads)
            .with_n_threads_batch(self.threads);
        let ctx = self.model.new_context(backend()?, params).map_err(|e| format!("번역 문맥 생성 실패: {e}"))?;
        Ok(Cached { ctx, kept: Vec::new() })
    }

    /// `tokens`를 KV 캐시에 넣는다. 캐시에 이미 같은 앞부분이 있으면 그 뒤만 계산한다(마지막 토큰은 늘 계산해 로짓을 얻는다).
    /// 돌려주는 배치의 마지막 토큰에 로짓이 있다.
    fn feed<'b>(&self, c: &mut Cached, tokens: &[LlamaToken]) -> Result<LlamaBatch<'b>, String> {
        let mut same = c.kept.iter().zip(tokens).take_while(|(a, b)| a == b).count().min(tokens.len().saturating_sub(1));
        if same < c.kept.len() {
            // 뒷부분만 지운다. 지울 수 없는 캐시면 모두 지우고 처음부터 계산한다.
            if !c.ctx.clear_kv_cache_seq(Some(0), Some(same as u32), None).unwrap_or(false) {
                c.ctx.clear_kv_cache();
                same = 0;
            }
            c.kept.truncate(same);
        }
        let mut batch = LlamaBatch::new(N_CTX as usize, 1);
        let last = tokens.len() - 1;
        for (i, &t) in tokens.iter().enumerate().skip(same) {
            batch.add(t, i as i32, &[0], i == last).map_err(|e| e.to_string())?;
        }
        if let Err(e) = c.ctx.decode(&mut batch) {
            c.ctx.clear_kv_cache();
            c.kept.clear();
            return Err(format!("번역 실패: {e}"));
        }
        c.kept.extend_from_slice(&tokens[same..]);
        Ok(batch)
    }

    /// `cancel`이 true를 돌려주면 생성 도중에 멈추고 `Ok(None)`을 준다.
    pub fn translate(&self, _lang: Lang, text: &str, cancel: &dyn Fn() -> bool) -> Result<Option<String>, String> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(Some(String::new()));
        }
        let vocab = self.model.vocab();
        let tokens = vocab.tokenize(prompt(text).as_bytes(), false, true);
        if tokens.len() + MAX_NEW_TOKENS > N_CTX as usize {
            return Err(format!("원문이 너무 깁니다({}토큰)", tokens.len()));
        }

        let mut cache = self.cache.lock().unwrap();
        if cancel() {
            return Ok(None); // 기다리는 동안 취소됐다(탐색).
        }
        let c = match cache.as_mut() {
            Some(c) => c,
            None => cache.insert(self.new_context()?),
        };
        let mut batch = self.feed(c, &tokens)?;

        let mut sampler = LlamaSampler::chain_simple([
            LlamaSampler::penalties(self.model.n_vocab(), 64, REPEAT_PENALTY, 0.0, 0.0),
            LlamaSampler::greedy(),
        ]);
        let mut out = Vec::new();
        for _ in 0..MAX_NEW_TOKENS {
            if cancel() {
                return Ok(None);
            }
            let token = sampler.sample(&c.ctx, batch.n_tokens() - 1);
            sampler.accept(token);
            if vocab.is_eog(token) {
                break;
            }
            vocab.token_to_piece_into(token, &mut out, false, None);
            batch.clear();
            batch.add(token, c.kept.len() as i32, &[0], true).map_err(|e| e.to_string())?;
            if let Err(e) = c.ctx.decode(&mut batch) {
                c.ctx.clear_kv_cache();
                c.kept.clear();
                return Err(format!("번역 실패: {e}"));
            }
            c.kept.push(token);
        }
        Ok(Some(String::from_utf8_lossy(&out).trim().to_string()))
    }
}

/// 모델 카드의 "스타일" 번역 프롬프트(영어판)를 채팅 형식(chat_template.jinja)으로 감싼다. 시스템 프롬프트는 없다.
/// 기본 프롬프트는 문어체("~하는 것은 슬프지만요")가 많아, 드라마 자막 같은 구어체와 원문의 반말·존댓말을 지시한다.
/// 앞 대사를 문맥으로 넣는 방식(모델 카드의 배경 정보 프롬프트)도 재 봤으나 번역 시간이 두 배가 되고 나아지지 않았다.
fn prompt(text: &str) -> String {
    format!("{PROMPT_HEAD}{text}<｜hy_Assistant｜>")
}

/// 프롬프트에서 원문 앞까지. 모든 번역이 같으므로 KV 캐시에 남겨 두고 다시 쓴다.
const PROMPT_HEAD: &str = "<｜hy_begin▁of▁sentence｜><｜hy_User｜>Please translate the following text into Korean. \
     Note that the translation style must strictly conform to \
     [natural, conversational Korean as in TV drama subtitles; keep the speaker's casual or polite speech level]:\n\n";

/// 인식·동영상 디코딩과 CPU를 나눠 쓰므로 논리 코어의 절반을 쓴다. `ANYCALL_LLM_THREADS`로 바꿀 수 있다.
fn thread_count() -> i32 {
    if let Some(n) = std::env::var("ANYCALL_LLM_THREADS").ok().and_then(|v| v.parse().ok()).filter(|&n: &i32| n > 0) {
        return n;
    }
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get() as i32);
    (cores / 2).max(1)
}
