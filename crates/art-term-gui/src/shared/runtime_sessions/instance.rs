use super::*;

impl RuntimeSessions {
    pub(super) async fn configure_tools(
        hosts: &RuntimeHosts,
        conn: &Arc<Connection>,
        command: BrokerCommand<'_>,
    ) -> anyhow::Result<BrokerStatus> {
        let _guard = conn.preview_operation.lock().await;
        let (binding, snapshot) = Self::native_binding(hosts, conn)?;
        let ownership = Arc::new(OwnedShells {
            shells: conn.owned_shells.clone(),
            profile_id: ownership_key(&binding.profile),
        });
        let result = broker::execute(
            &hosts
                .admin()
                .map_err(|_| anyhow::anyhow!("Runtime 不可用"))?,
            snapshot,
            &binding.name,
            command,
            ownership,
            conn.preview_cancel.subscribe(),
            |binding, token, since, generation| {
                hosts.attach_token(binding, token, since, generation)
            },
        )
        .await
        .map_err(|_| anyhow::anyhow!("受控端工具設定未確認成功；請確認通用工具入口已安裝"))?;
        Self::native_still_current(hosts, conn, &binding)?;
        Ok(result)
    }
    pub(super) fn direct_snapshot(
        hosts: &RuntimeHosts,
        conn: &Connection,
    ) -> anyhow::Result<art_term_core::instance_mcp::DesktopSnapshot> {
        let selected = conn
            .selected_desktop
            .lock()
            .map_err(|_| anyhow::anyhow!("桌面狀態不可用"))?
            .clone()
            .context("請先選擇 instance-mcp 桌面")?;
        let snapshot = hosts
            .store()
            .map_err(|_| anyhow::anyhow!("設定不可用"))?
            .desktop(&selected.id)
            .map_err(|_| anyhow::anyhow!("桌面設定已變更，請重新選擇"))?;
        anyhow::ensure!(snapshot.profile == selected, "桌面設定已變更，請重新選擇");
        Ok(snapshot)
    }

    pub(super) async fn instance_screenshot(
        hosts: &RuntimeHosts,
        conn: &Arc<Connection>,
    ) -> anyhow::Result<ScreenshotDto> {
        let epoch = *conn.preview_cancel.borrow();
        let mut cancel = conn.preview_cancel.subscribe();
        let snapshot = Self::direct_snapshot(hosts, conn)?;
        let selected = snapshot.profile.clone();
        let shot = tokio::select! {
            _ = cancel.changed() => anyhow::bail!("桌面預覽已取消"),
            result = art_term_core::instance_mcp::screenshot(snapshot) => result?,
        };
        anyhow::ensure!(
            !conn.closed.load(Ordering::SeqCst)
                && conn.desktop_enabled.load(Ordering::SeqCst)
                && *conn.preview_cancel.borrow() == epoch
                && Self::direct_snapshot(hosts, conn)?.profile == selected,
            "桌面或連線已變更"
        );
        Ok(ScreenshotDto {
            mime: shot.mime.as_str().to_owned(),
            base64: shot.to_base64(),
            source: selected.name,
            desktop_id: Some(selected.id),
            desktop_revision: Some(selected.revision),
            captured_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_millis() as u64,
        })
    }
    pub(super) async fn configure_selected(
        hosts: &RuntimeHosts,
        conn: &Arc<Connection>,
        profile: &art_term_core::instance_mcp::DesktopProfile,
    ) -> anyhow::Result<bool> {
        let snapshot = hosts
            .store()
            .map_err(|_| anyhow::anyhow!("設定不可用"))?
            .desktop(&profile.id)
            .map_err(|_| anyhow::anyhow!("桌面已變更"))?;
        anyhow::ensure!(snapshot.profile == *profile, "桌面已變更");
        // Preview is independent of an installed/running adapter. No false tool-ready claim.
        Ok(
            Self::configure_tools(hosts, conn, BrokerCommand::Configure(&snapshot))
                .await
                .map(|status| status.confirms_profile(profile))
                .unwrap_or(false),
        )
    }
    pub async fn restore_instance(
        &self,
        hosts: &RuntimeHosts,
        id: &str,
    ) -> anyhow::Result<Option<InstanceSelection>> {
        let conn = self
            .connection(id)
            .map_err(|_| anyhow::anyhow!("連線已結束"))?;
        let _guard = conn.desktop_operation.lock().await;
        let epoch = *conn.preview_cancel.borrow();
        let mut cancel = conn.preview_cancel.subscribe();
        let status = Self::configure_tools(hosts, &conn, BrokerCommand::Current)
            .await
            .context("Shell broker 查詢失敗")?;
        let store = hosts.store().map_err(|_| anyhow::anyhow!("設定不可用"))?;
        let desktops = store.desktops().context("桌面清單讀取失敗")?;
        let Some(plan) = RestorePlan::resolve(&status, &desktops)? else {
            return Ok(None);
        };
        let snapshot = store
            .desktop(&plan.profile().id)
            .context("桌面憑證讀取失敗")?;
        anyhow::ensure!(snapshot.profile == *plan.profile(), "桌面設定已變更");
        tokio::select! {
            _ = cancel.changed() => anyhow::bail!("桌面恢復已取消"),
            result = art_term_core::instance_mcp::screenshot(snapshot) => { result.context("桌面預覽重新驗證失敗")?; }
        }
        anyhow::ensure!(
            !conn.closed.load(Ordering::SeqCst) && *conn.preview_cancel.borrow() == epoch,
            "桌面恢復已取消"
        );
        // Restoring a local preview must not change the live Shell's identity,
        // credentials or generation, including an assignment from another App.
        let tool_ready = Self::configure_tools(
            hosts,
            &conn,
            BrokerCommand::Verify {
                expected_targets: plan.expected_targets(),
            },
        )
        .await
        .is_ok_and(|verified| verified.matches_verified(&status));
        let current = Self::configure_tools(hosts, &conn, BrokerCommand::Current)
            .await
            .context("Shell broker 重新核對失敗")?;
        let latest = store
            .desktop(&plan.profile().id)
            .context("桌面憑證讀取失敗")?
            .profile;
        anyhow::ensure!(
            !conn.closed.load(Ordering::SeqCst) && *conn.preview_cancel.borrow() == epoch,
            "桌面恢復已取消"
        );
        let profile = plan.confirm(&current, &latest)?;
        *conn
            .selected_desktop
            .lock()
            .map_err(|_| anyhow::anyhow!("桌面狀態不可用"))? = Some(profile.clone());
        conn.desktop_enabled.store(true, Ordering::SeqCst);
        Ok(Some(InstanceSelection {
            desktop: profile,
            tool_ready,
        }))
    }
    pub async fn select_instance(
        &self,
        hosts: &RuntimeHosts,
        id: &str,
        desktop_id: &str,
        revision: u64,
    ) -> anyhow::Result<InstanceSelection> {
        let conn = self
            .connection(id)
            .map_err(|_| anyhow::anyhow!("連線已結束"))?;
        conn.desktop_enabled.store(false, Ordering::SeqCst);
        conn.preview_cancel.send_modify(|n| *n = n.wrapping_add(1));
        let epoch = *conn.preview_cancel.borrow();
        let _guard = conn.desktop_operation.lock().await;
        anyhow::ensure!(
            !conn.closed.load(Ordering::SeqCst) && *conn.preview_cancel.borrow() == epoch,
            "桌面選擇已取消"
        );
        // A live binding, rather than a saved Host capability, authorizes this per-tab selection.
        Self::native_binding(hosts, &conn)?;
        let snapshot = hosts
            .store()
            .map_err(|_| anyhow::anyhow!("設定不可用"))?
            .desktop(desktop_id)
            .map_err(|_| anyhow::anyhow!("桌面已變更"))?;
        anyhow::ensure!(snapshot.profile.revision == revision, "桌面已變更");
        let profile = snapshot.profile.clone();
        let mut cancel = conn.preview_cancel.subscribe();
        tokio::select! {
            _ = cancel.changed() => anyhow::bail!("桌面選擇已取消"),
            result = art_term_core::instance_mcp::screenshot(snapshot) => { result?; }
        }
        anyhow::ensure!(*conn.preview_cancel.borrow() == epoch, "桌面選擇已取消");
        let has_previous = conn
            .selected_desktop
            .lock()
            .map_err(|_| anyhow::anyhow!("桌面狀態不可用"))?
            .is_some();
        if has_previous {
            Self::clear_selected(hosts, &conn).await?;
        }
        anyhow::ensure!(*conn.preview_cancel.borrow() == epoch, "桌面選擇已取消");
        let tool_ready = Self::configure_selected(hosts, &conn, &profile).await?;
        anyhow::ensure!(
            !conn.closed.load(Ordering::SeqCst)
                && *conn.preview_cancel.borrow() == epoch
                && hosts
                    .store()
                    .map_err(|_| anyhow::anyhow!("設定不可用"))?
                    .desktop(desktop_id)
                    .map_err(|_| anyhow::anyhow!("桌面已變更"))?
                    .profile
                    == profile,
            "桌面或連線已變更"
        );
        *conn
            .selected_desktop
            .lock()
            .map_err(|_| anyhow::anyhow!("桌面狀態不可用"))? = Some(profile.clone());
        conn.desktop_enabled.store(true, Ordering::SeqCst);
        Ok(InstanceSelection {
            desktop: profile,
            tool_ready,
        })
    }
    pub async fn clear_instance(&self, hosts: &RuntimeHosts, id: &str) -> anyhow::Result<()> {
        let conn = self
            .connection(id)
            .map_err(|_| anyhow::anyhow!("連線已結束"))?;
        conn.desktop_enabled.store(false, Ordering::SeqCst);
        conn.preview_cancel.send_modify(|n| *n = n.wrapping_add(1));
        let _guard = conn.desktop_operation.lock().await;
        Self::clear_selected(hosts, &conn).await
    }

    async fn clear_selected(hosts: &RuntimeHosts, conn: &Arc<Connection>) -> anyhow::Result<()> {
        let status = Self::configure_tools(hosts, conn, BrokerCommand::Clear).await?;
        anyhow::ensure!(status.is_cleared(), "遠端工具取消尚未確認");
        *conn
            .selected_desktop
            .lock()
            .map_err(|_| anyhow::anyhow!("桌面狀態不可用"))? = None;
        Ok(())
    }
}
