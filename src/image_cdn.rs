// 图片 CDN 线路池
// 测速保留最快的三条 CDN，所有图片共享当前首选线路；
// 线路故障时移出线路池并中断仍在使用它的请求，线路池耗尽后重新测速。

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use bytes::Bytes;
use jm_downloader_rs::AppError;
use reqwest::{Client, StatusCode};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::domain_selector::probe_api_endpoints;

type Result<T> = std::result::Result<T, AppError>;

/// 线路池保留的 CDN 数量。
const ACTIVE_HOST_COUNT: usize = 3;
/// setting 接口未下发可用 CDN 时使用的备用 CDN。
const FALLBACK_IMAGE_HOST: &str = "cdn-msp3.jmdanjonproxy.vip";
/// 测速使用的占位图路径，校验连通性和响应内容。
const IMAGE_PROBE_PATH: &str = "/media/users/nopic-.gif?v=0";
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_CONCURRENCY: usize = 6;
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36";
const REFERER: &str = "https://www.jmcomic.me/";

/// 线路池中的一条 CDN。
struct CdnHost {
    host: String,
    /// 线路被移出线路池时触发，中断所有仍在使用它的请求。
    removed: CancellationToken,
}

/// 线路池状态。
struct PoolState {
    /// 按测速结果排序的可用线路，第一条为当前下载线路。
    hosts: Vec<Arc<CdnHost>>,
    /// 每次重新测速后递增，用于合并并发的测速请求。
    generation: u64,
}

/// 单次图片请求的失败类型。
enum FetchError {
    /// 图片在服务器上不存在，换线路无意义。
    NotFound(AppError),
    /// 线路故障，需要移出线路池。
    Host(AppError),
}

/// 进程内共享的图片 CDN 线路池。
pub struct ImageCdnPool {
    state: Mutex<PoolState>,
    refresh_lock: tokio::sync::Mutex<()>,
    probe_client: Client,
}

impl ImageCdnPool {
    /// 创建空线路池。
    ///
    /// # 返回
    /// 创建成功时返回线路池，测速客户端初始化失败时返回应用错误。
    pub fn new() -> Result<Self> {
        let probe_client = Client::builder()
            .timeout(PROBE_TIMEOUT)
            .build()
            .map_err(|e| AppError::Internal(format!("创建 CDN 测速客户端失败: {}", e)))?;
        Ok(Self {
            state: Mutex::new(PoolState {
                hosts: Vec::new(),
                generation: 0,
            }),
            refresh_lock: tokio::sync::Mutex::new(()),
            probe_client,
        })
    }

    /// 执行首次测速并填充线路池。
    pub async fn initialize(&self) {
        let generation = self.lock_state().generation;
        self.refresh(generation).await;
    }

    /// 从当前首选 CDN 下载图片，线路故障时切换到下一条线路重新下载。
    ///
    /// # 参数
    /// - `client`: 图片 HTTP 客户端。
    /// - `chapter_id`: 章节 ID。
    /// - `filename`: 图片文件名。
    ///
    /// # 返回
    /// 返回图片字节；图片不存在，或重新测速后线路池再次耗尽时返回错误。
    pub async fn download_image(
        &self,
        client: &Client,
        chapter_id: i64,
        filename: &str,
    ) -> Result<Bytes> {
        let mut refreshed = false;
        loop {
            let (current, generation) = {
                let state = self.lock_state();
                (state.hosts.first().cloned(), state.generation)
            };
            let Some(host) = current else {
                if refreshed {
                    return Err(AppError::Internal(format!(
                        "图片 {}/{} 在重新测速后的所有 CDN 上均下载失败",
                        chapter_id, filename
                    )));
                }
                refreshed = true;
                self.refresh(generation).await;
                continue;
            };

            let url = format!(
                "https://{}/media/photos/{}/{}",
                host.host, chapter_id, filename
            );
            let result = tokio::select! {
                result = fetch_image(client, &url) => result,
                // 线路已被其他请求判定故障，放弃本次请求并改用新线路
                _ = host.removed.cancelled() => continue,
            };
            match result {
                Ok(bytes) => return Ok(bytes),
                Err(FetchError::NotFound(error)) => return Err(error),
                Err(FetchError::Host(error)) => self.remove(&host, &error),
            }
        }
    }

    /// 将实际请求失败的线路移出线路池，并中断所有仍在使用它的请求。
    ///
    /// # 参数
    /// - `failed`: 请求失败的线路。
    /// - `error`: 失败原因。
    fn remove(&self, failed: &Arc<CdnHost>, error: &AppError) {
        let mut state = self.lock_state();
        // 线路可能已被其他请求移除，或线路池已重新测速，此时不能误删新线路
        let Some(position) = state.hosts.iter().position(|host| Arc::ptr_eq(host, failed)) else {
            return;
        };
        state.hosts.remove(position);
        failed.removed.cancel();
        match state.hosts.first() {
            Some(next) => warn!(
                "图片 CDN {} 故障，切换到 {}: {}",
                failed.host, next.host, error
            ),
            None => warn!(
                "图片 CDN {} 故障，线路池已耗尽，将重新测速: {}",
                failed.host, error
            ),
        }
    }

    /// 重新测速并替换线路池，多个请求同时触发时只执行一次。
    ///
    /// # 参数
    /// - `observed_generation`: 调用方观察到线路池为空时的代数。
    async fn refresh(&self, observed_generation: u64) {
        let _guard = self.refresh_lock.lock().await;
        let generation = self.lock_state().generation;
        if generation != observed_generation {
            // 其他请求已完成测速，直接复用结果
            return;
        }
        let hosts = self.discover_hosts().await;
        info!("图片 CDN 线路池: {}", hosts.join(" > "));
        let mut state = self.lock_state();
        state.hosts = hosts
            .into_iter()
            .map(|host| {
                Arc::new(CdnHost {
                    host,
                    removed: CancellationToken::new(),
                })
            })
            .collect();
        state.generation += 1;
    }

    /// 从各 API 线路的 setting 接口收集 CDN，测速后保留最快的三条。
    ///
    /// # 返回
    /// 返回按延迟排序的非空 CDN 列表，全部不可用时返回备用 CDN。
    async fn discover_hosts(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let candidates: Vec<String> = match probe_api_endpoints().await {
            Ok(endpoints) => endpoints
                .into_iter()
                .filter_map(|endpoint| endpoint.image_host)
                .filter(|host| seen.insert(host.clone()))
                .collect(),
            Err(error) => {
                warn!("获取图片 CDN 候选列表失败: {}", error);
                Vec::new()
            }
        };
        info!("获取到 {} 个图片 CDN 候选，开始测速", candidates.len());

        let mut ranked = self.rank_hosts(candidates).await;
        if ranked.is_empty() {
            warn!("没有可用的图片 CDN，使用备用 CDN {}", FALLBACK_IMAGE_HOST);
            ranked.push(FALLBACK_IMAGE_HOST.to_owned());
        }
        ranked.truncate(ACTIVE_HOST_COUNT);
        ranked
    }

    /// 有限并发测速候选 CDN，按延迟升序排列可用线路。
    ///
    /// # 参数
    /// - `candidates`: 候选 CDN 主机名。
    ///
    /// # 返回
    /// 返回按延迟排序的可用 CDN，全部失败时返回空列表。
    async fn rank_hosts(&self, candidates: Vec<String>) -> Vec<String> {
        let mut pending = candidates.into_iter();
        let mut probes = JoinSet::new();
        let mut available = Vec::new();
        loop {
            while probes.len() < PROBE_CONCURRENCY {
                let Some(host) = pending.next() else {
                    break;
                };
                let client = self.probe_client.clone();
                probes.spawn(async move {
                    let result = probe_host(&client, &host).await;
                    (host, result)
                });
            }
            let Some(result) = probes.join_next().await else {
                break;
            };
            match result {
                Ok((host, Ok(elapsed))) => {
                    info!("图片 CDN {} 可用，耗时 {} ms", host, elapsed.as_millis());
                    available.push((host, elapsed));
                }
                Ok((host, Err(error))) => warn!("图片 CDN {} 测速失败: {}", host, error),
                Err(error) => warn!("图片 CDN 测速任务失败: {}", error),
            }
        }
        available.sort_by_key(|(_, elapsed)| *elapsed);
        available.into_iter().map(|(host, _)| host).collect()
    }

    /// 获取线路池状态锁，锁中毒时继续使用内部数据。
    ///
    /// # 返回
    /// 线路池状态的互斥锁守卫。
    fn lock_state(&self) -> MutexGuard<'_, PoolState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 请求占位图测速，要求响应成功且正文非空。
///
/// # 参数
/// - `client`: 具有请求超时的 HTTP 客户端。
/// - `host`: CDN 主机名。
///
/// # 返回
/// 返回完整请求耗时，线路不可用时返回错误。
async fn probe_host(client: &Client, host: &str) -> Result<Duration> {
    let started = Instant::now();
    let response = client
        .get(format!("https://{}{}", host, IMAGE_PROBE_PATH))
        .header("user-agent", USER_AGENT)
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("请求失败: {}", e)))?;
    let status = response.status();
    if !status.is_success() {
        return Err(AppError::Internal(format!("HTTP 状态: {}", status)));
    }
    let body = response
        .bytes()
        .await
        .map_err(|e| AppError::Internal(format!("读取响应失败: {}", e)))?;
    if body.is_empty() {
        return Err(AppError::Internal("响应为空".to_string()));
    }
    Ok(started.elapsed())
}

/// 请求一次图片，并区分图片不存在与线路故障。
///
/// # 参数
/// - `client`: 图片 HTTP 客户端。
/// - `url`: 图片完整地址。
///
/// # 返回
/// 返回有效的图片字节，失败时返回失败类型。
async fn fetch_image(client: &Client, url: &str) -> std::result::Result<Bytes, FetchError> {
    let response = client
        .get(url)
        .header("user-agent", USER_AGENT)
        .header("referer", REFERER)
        .send()
        .await
        .map_err(|e| FetchError::Host(AppError::Internal(format!("请求 {} 失败: {}", url, e))))?;
    let status = response.status();
    if status == StatusCode::NOT_FOUND || status == StatusCode::GONE {
        return Err(FetchError::NotFound(AppError::Internal(format!(
            "图片 {} 不存在: HTTP {}",
            url, status
        ))));
    }
    if !status.is_success() {
        return Err(FetchError::Host(AppError::Internal(format!(
            "下载 {} 失败: HTTP {}",
            url, status
        ))));
    }
    let bytes = response.bytes().await.map_err(|e| {
        FetchError::Host(AppError::Internal(format!(
            "读取 {} 响应失败: {}",
            url, e
        )))
    })?;
    // 空响应或 HTML 拦截页等非图片内容同样视为线路故障
    if image::guess_format(&bytes).is_err() {
        return Err(FetchError::Host(AppError::Internal(format!(
            "{} 返回的不是图片数据 ({} 字节)",
            url,
            bytes.len()
        ))));
    }
    Ok(bytes)
}
