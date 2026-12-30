use super::*;

/// Cached typed JSON serialization (`{"conversations":[...]}`) and content
/// ETag for one tenant's conversation list view.
#[derive(Clone, Debug)]
pub struct ConversationListSnapshot {
    pub etag: String,
    pub body: Arc<[u8]>,
}

#[derive(Default)]
pub(super) struct TenantListState {
    pub(super) revision: u64,
    pub(super) ids: HashSet<String>,
    /// `[0]` = `include_children = false`, `[1]` = `include_children = true`.
    pub(super) snapshots: [Option<(u64, ConversationListSnapshot)>; 2],
}

#[derive(Default)]
pub(super) struct ConversationListIndex {
    pub(super) hydrated: bool,
    pub(super) root_mtime: Option<std::time::SystemTime>,
    pub(super) tenants: HashMap<String, TenantListState>,
    pub(super) owners: HashMap<String, String>,
    pub(super) disk_ids: HashSet<String>,
}

pub(super) fn content_etag(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(bytes);
    let mut etag = String::with_capacity(38);
    etag.push_str("\"v1-");
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut etag, "{byte:02x}");
    }
    etag.push('"');
    etag
}

#[derive(Clone)]
pub(super) struct StoreDelta {
    pub(super) generation: u64,
    pub(super) delta: PendingDelta<Option<ConversationEventHub>>,
}

impl ConversationStore {
    pub(super) fn lock_list_index(&self) -> std::sync::MutexGuard<'_, ConversationListIndex> {
        self.list_index
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Record a manifest insert or update in the per-tenant list index,
    /// invalidating cached response snapshots for affected tenants.
    pub(in crate::conversation) fn note_manifest_changed(&self, manifest: &ConversationManifest) {
        let mut index = self.lock_list_index();
        let prev_owner = index
            .owners
            .insert(manifest.id.clone(), manifest.owner_id.clone());
        if let Some(prev) = prev_owner {
            if prev != manifest.owner_id {
                if let Some(old_tenant) = index.tenants.get_mut(&prev) {
                    old_tenant.ids.remove(&manifest.id);
                    old_tenant.revision = old_tenant.revision.wrapping_add(1);
                    old_tenant.snapshots = [None, None];
                }
            }
        }
        if !manifest.ephemeral {
            index.disk_ids.insert(manifest.id.clone());
        }
        let tenant = index.tenants.entry(manifest.owner_id.clone()).or_default();
        tenant.ids.insert(manifest.id.clone());
        tenant.revision = tenant.revision.wrapping_add(1);
        tenant.snapshots = [None, None];
    }

    /// Record a manifest removal in the per-tenant list index.
    pub(super) fn note_manifest_removed(&self, conversation_id: &str) {
        let mut index = self.lock_list_index();
        index.disk_ids.remove(conversation_id);
        if let Some(owner_id) = index.owners.remove(conversation_id) {
            if let Some(tenant) = index.tenants.get_mut(&owner_id) {
                tenant.ids.remove(conversation_id);
                tenant.revision = tenant.revision.wrapping_add(1);
                tenant.snapshots = [None, None];
            }
        }
    }

    pub(super) async fn current_root_mtime(&self) -> Option<std::time::SystemTime> {
        tokio::fs::metadata(&self.root)
            .await
            .ok()
            .and_then(|meta| meta.modified().ok())
    }

    pub(super) async fn refresh_root_mtime_if_hydrated(&self) {
        let hydrated = self.lock_list_index().hydrated;
        if !hydrated {
            return;
        }
        let mtime = self.current_root_mtime().await;
        let mut index = self.lock_list_index();
        if index.hydrated {
            index.root_mtime = mtime;
        }
    }

    /// Ensure the per-tenant list index reflects the conversations on disk.
    /// Warm calls whose `self.root` directory mtime has not changed cost a
    /// single `stat` syscall.
    pub(super) async fn ensure_list_index(&self) -> Result<(), AppError> {
        let mtime = self.current_root_mtime().await;
        {
            let index = self.lock_list_index();
            if index.hydrated && index.root_mtime == mtime {
                return Ok(());
            }
        }
        self.reconcile_list_index().await?;
        Ok(())
    }

    /// Full directory calibration: discovers externally added or removed
    /// conversation folders under `self.root` and syncs the per-tenant index.
    pub(super) async fn reconcile_list_index(&self) -> Result<usize, AppError> {
        let pre_mtime = self.current_root_mtime().await;
        let mut directory = tokio::fs::read_dir(&self.root).await?;
        let mut disk_present = HashSet::new();
        while let Some(entry) = directory.next_entry().await? {
            if !entry.file_type().await?.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().to_string();
            if validate_id(&id).is_err() {
                continue;
            }
            disk_present.insert(id);
        }

        let mut unreadable = 0usize;
        for id in &disk_present {
            if !self.manifests.contains_key(id) {
                if let Err(error) = self.get(id).await {
                    unreadable += 1;
                    tracing::warn!(
                        conversation_id = %id,
                        error = %error,
                        "skipping unreadable conversation"
                    );
                }
            }
        }

        let mut index = self.lock_list_index();
        let removed: Vec<String> = index
            .disk_ids
            .iter()
            .filter(|id| !disk_present.contains(*id))
            .cloned()
            .collect();
        for id in removed {
            index.disk_ids.remove(&id);
            if !self.is_ephemeral(&id) {
                self.manifests.remove(&id);
                if let Some(owner_id) = index.owners.remove(&id) {
                    if let Some(tenant) = index.tenants.get_mut(&owner_id) {
                        if tenant.ids.remove(&id) {
                            tenant.revision = tenant.revision.wrapping_add(1);
                            tenant.snapshots = [None, None];
                        }
                    }
                }
            }
        }

        for id in &disk_present {
            let Some(cached) = self.manifests.get(id) else {
                continue;
            };
            let owner_id = cached.manifest.owner_id.clone();
            drop(cached);
            index.disk_ids.insert(id.clone());
            let prev_owner = index.owners.insert(id.clone(), owner_id.clone());
            if prev_owner.as_deref() != Some(owner_id.as_str()) {
                if let Some(prev) = prev_owner {
                    if let Some(old_tenant) = index.tenants.get_mut(&prev) {
                        if old_tenant.ids.remove(id) {
                            old_tenant.revision = old_tenant.revision.wrapping_add(1);
                            old_tenant.snapshots = [None, None];
                        }
                    }
                }
                let tenant = index.tenants.entry(owner_id).or_default();
                tenant.ids.insert(id.clone());
                tenant.revision = tenant.revision.wrapping_add(1);
                tenant.snapshots = [None, None];
            } else if let Some(tenant) = index.tenants.get_mut(&owner_id) {
                if tenant.ids.insert(id.clone()) {
                    tenant.revision = tenant.revision.wrapping_add(1);
                    tenant.snapshots = [None, None];
                }
            }
        }

        for manifest in self.ephemeral_manifests() {
            let id = manifest.id;
            let owner_id = manifest.owner_id;
            let prev_owner = index.owners.insert(id.clone(), owner_id.clone());
            if prev_owner.as_deref() != Some(owner_id.as_str()) {
                if let Some(prev) = prev_owner {
                    if let Some(old_tenant) = index.tenants.get_mut(&prev) {
                        if old_tenant.ids.remove(&id) {
                            old_tenant.revision = old_tenant.revision.wrapping_add(1);
                            old_tenant.snapshots = [None, None];
                        }
                    }
                }
                let tenant = index.tenants.entry(owner_id).or_default();
                tenant.ids.insert(id);
                tenant.revision = tenant.revision.wrapping_add(1);
                tenant.snapshots = [None, None];
            }
        }

        index.hydrated = true;
        index.root_mtime = pre_mtime;
        Ok(unreadable)
    }

    /// Lists all conversations using the calibrated in-memory list index.
    pub async fn list(&self) -> Result<Vec<ConversationManifest>, AppError> {
        self.ensure_list_index().await?;
        let ids: Vec<String> = {
            let index = self.lock_list_index();
            index.owners.keys().cloned().collect()
        };
        let mut manifests = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(cached) = self.manifests.get(&id) {
                manifests.push(cached.manifest.clone());
            }
        }
        manifests.sort_by_key(|manifest| std::cmp::Reverse(manifest.updated_at));
        Ok(manifests)
    }

    /// Lists conversations belonging to `owner_id` using the per-tenant index.
    pub async fn list_owned(&self, owner_id: &str) -> Result<Vec<ConversationManifest>, AppError> {
        self.ensure_list_index().await?;
        let ids: Vec<String> = {
            let index = self.lock_list_index();
            index
                .tenants
                .get(owner_id)
                .map(|tenant| tenant.ids.iter().cloned().collect())
                .unwrap_or_default()
        };
        let mut manifests = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(cached) = self.manifests.get(&id) {
                if cached.manifest.owner_id == owner_id {
                    manifests.push(cached.manifest.clone());
                }
            }
        }
        manifests.sort_by_key(|manifest| std::cmp::Reverse(manifest.updated_at));
        Ok(manifests)
    }

    /// Returns a cached typed JSON serialization (`{"conversations":[...]}`)
    /// and content ETag for `owner_id`'s list view. Unchanged warm requests
    /// skip sorting, cloning, JSON serialization and hashing completely.
    pub async fn list_owned_snapshot(
        &self,
        owner_id: &str,
        include_children: bool,
    ) -> Result<ConversationListSnapshot, AppError> {
        self.ensure_list_index().await?;
        let slot = usize::from(include_children);
        let (revision, ids) = {
            let index = self.lock_list_index();
            if let Some(tenant) = index.tenants.get(owner_id) {
                if let Some((cached_rev, snapshot)) = &tenant.snapshots[slot] {
                    if *cached_rev == tenant.revision {
                        return Ok(snapshot.clone());
                    }
                }
                (
                    tenant.revision,
                    tenant.ids.iter().cloned().collect::<Vec<_>>(),
                )
            } else {
                (0u64, Vec::new())
            }
        };

        let mut manifests = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(cached) = self.manifests.get(&id) {
                let manifest = &cached.manifest;
                if manifest.owner_id == owner_id
                    && (include_children || manifest.parent_conversation_id.is_none())
                {
                    manifests.push(manifest.clone());
                }
            }
        }
        manifests.sort_by_key(|manifest| std::cmp::Reverse(manifest.updated_at));

        #[derive(Serialize)]
        struct ConversationsListBody<'a> {
            conversations: &'a [ConversationManifest],
        }
        let bytes = serde_json::to_vec(&ConversationsListBody {
            conversations: &manifests,
        })?;
        let snapshot = ConversationListSnapshot {
            etag: content_etag(&bytes),
            body: Arc::from(bytes),
        };

        let mut index = self.lock_list_index();
        let tenant = index.tenants.entry(owner_id.to_owned()).or_default();
        if tenant.revision == revision {
            tenant.snapshots[slot] = Some((revision, snapshot.clone()));
        }
        Ok(snapshot)
    }

    /// [`Self::list`] and how many conversation directories it skipped
    /// because their manifest could not be read.
    pub async fn list_counting_unreadable(
        &self,
    ) -> Result<(Vec<ConversationManifest>, usize), AppError> {
        let unreadable = self.reconcile_list_index().await?;
        let ids: Vec<String> = {
            let index = self.lock_list_index();
            index.owners.keys().cloned().collect()
        };
        let mut manifests = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(cached) = self.manifests.get(&id) {
                manifests.push(cached.manifest.clone());
            }
        }
        manifests.sort_by_key(|manifest| std::cmp::Reverse(manifest.updated_at));
        Ok((manifests, unreadable))
    }
}
