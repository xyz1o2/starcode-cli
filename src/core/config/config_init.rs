use crate::core::config::Config;

impl Config {
    pub async fn initialize(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        if self.initialized {
            return Err("Config was already initialized".into());
        }
        // 启动即确保 `.star/` 被本机 git exclude 覆盖；不依赖 watcher 是否启动，
        // headless 路径同样不会把运行期状态目录暴露给 `git status`。
        let _ = crate::utils::git_self_exclude::ensure_star_excluded(self.project_root());
        let bootstrap =
            crate::core::config::runtime_bootstrap::build_runtime_services(self, None).await?;
        self.install_runtime_services(bootstrap.services);

        self.initialized = true;
        Ok(())
    }
}
