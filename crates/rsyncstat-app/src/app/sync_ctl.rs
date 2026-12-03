//! Compare, plan and run a sync; space summaries.

use super::*;

impl RsyncStatApp {
    /// Match glow for `pane`, from the other pane's hover on the previous frame.
    /// Selection does not keep the glow after the pointer leaves.
    pub(super) fn partner_highlight_rel(other_hover: &Option<Vec<String>>) -> Option<Vec<String>> {
        other_hover.as_ref().map(|path| ui::rel_within_root(path))
    }

    pub(super) fn rules_key(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            self.files_include,
            pattern_options_key(self.include_options),
            self.files_exclude,
            pattern_options_key(self.exclude_options),
            self.use_preset_excludes
        )
    }

    pub(super) fn refresh_compare(&mut self) {
        self.compare_dirty = false;
        if self.source.tree.is_none() || self.target.tree.is_none() {
            self.compare = None;
            return;
        }
        self.compare = Some(rsyncstat_plan::compare_indexes(
            &self.source.file_sizes,
            &self.target.file_sizes,
        ));
        self.preview = Some(self.build_plan());
        self.preview_key = self.rules_key();
    }

    pub(super) fn build_plan(&self) -> SyncPlan {
        match (self.source.tree.as_ref(), self.target.tree.as_ref()) {
            (Some(a), Some(b)) => rsyncstat_plan::plan_sync(
                a,
                b,
                &rsyncstat_plan::rules_from_patterns(
                    &self.files_include,
                    self.include_options,
                    &self.files_exclude,
                    self.exclude_options,
                    self.use_preset_excludes,
                ),
            ),
            _ => SyncPlan::default(),
        }
    }

    pub(super) fn apply_excludes(&mut self) {
        if self.syncing {
            return;
        }
        let (filter, errors) = FilterSet::from_rules(
            &self.files_include,
            self.include_options,
            &self.files_exclude,
            self.exclude_options,
            self.use_preset_excludes,
        );
        self.filter = Arc::new(filter);
        self.pattern_warning = errors.join("\n");
        self.rescan_open_folders();
        self.sync_status =
            "Include and exclude patterns applied. Open folders are scanning again.".to_string();
    }

    pub(super) fn apply_named_preset(&mut self, name: &str) {
        if self.syncing {
            return;
        }
        let Some(preset) = self
            .named_presets
            .iter()
            .find(|preset| preset.name == name)
            .cloned()
        else {
            self.sync_status = format!(
                "Preset \"{name}\" is no longer in {}.",
                crate::presets::FILE_NAME
            );
            return;
        };
        if preset.is_empty() {
            self.sync_status = format!("Preset \"{name}\" has no include or exclude patterns.");
            return;
        }
        preset.apply_to(&mut self.files_include, &mut self.files_exclude);
        self.apply_excludes();
        self.sync_status =
            format!("Added \"{name}\" to include/exclude. Open folders are scanning again.");
    }

    pub(super) fn save_named_preset(&mut self, raw_name: &str) -> Result<(), String> {
        let name = rsyncstat_filter::validate_preset_name(raw_name)?;
        let include = rsyncstat_filter::field_patterns(&self.files_include);
        let exclude = rsyncstat_filter::field_patterns(&self.files_exclude);
        if include.is_empty() && exclude.is_empty() {
            return Err("Type include or exclude patterns before saving a preset.".to_string());
        }
        let preset = rsyncstat_filter::NamedPreset {
            name: name.clone(),
            include,
            exclude,
        };
        let mut next = self.named_presets.clone();
        let created = rsyncstat_filter::upsert_preset(&mut next, preset);
        crate::presets::save(&self.preset_file, &next)?;
        self.named_presets = next;
        self.sync_status = if created {
            format!("Saved preset \"{name}\" to {}.", self.preset_file.display())
        } else {
            format!(
                "Updated preset \"{name}\" in {}.",
                self.preset_file.display()
            )
        };
        Ok(())
    }

    pub(super) fn save_preset_modal(&mut self, ctx: &egui::Context) {
        let Some(mut name) = self.preset_name_draft.clone() else {
            return;
        };
        let focus = self.preset_dialog_focus;
        self.preset_dialog_focus = false;
        let outcome = ui::save_preset_dialog(ctx, &mut name, &self.preset_dialog_error, focus);
        self.preset_name_draft = Some(name.clone());
        match outcome {
            ui::SavePresetOutcome::Stay => {}
            ui::SavePresetOutcome::Cancel => {
                self.preset_name_draft = None;
                self.preset_dialog_error.clear();
            }
            ui::SavePresetOutcome::Save => match self.save_named_preset(&name) {
                Ok(()) => {
                    self.preset_name_draft = None;
                    self.preset_dialog_error.clear();
                }
                Err(message) => {
                    self.preset_dialog_error = message;
                    self.preset_dialog_focus = true;
                }
            },
        }
    }

    pub(super) fn start_sync(&mut self) {
        if self.syncing || !self.folders_idle() {
            return;
        }
        if self.source.tree.is_none() || self.target.tree.is_none() {
            self.sync_status = "Scan both folders before syncing.".to_string();
            return;
        }
        let plan = self.build_plan();
        self.preview = Some(plan.clone());
        self.preview_key = self.rules_key();
        if plan.copy_count() == 0 {
            self.sync_status = "Nothing to copy with these settings.".to_string();
            return;
        }
        self.begin_sync(plan, "Copying");
    }

    pub(super) fn start_selection_copy(&mut self, from: ActivePane) {
        if !self.folders_idle() {
            return;
        }
        match self.build_selection_copy(from) {
            Ok(job) => self.enqueue_copy(job),
            Err(message) => self.sync_status = message,
        }
    }

    fn build_selection_copy(&self, from: ActivePane) -> Result<copy_queue::QueuedCopy, String> {
        let (Some(source_tree), Some(target_tree)) =
            (self.source.tree.as_ref(), self.target.tree.as_ref())
        else {
            return Err("Scan both folders before copying.".to_string());
        };
        let pane = self.pane(from);
        let Some(path) = pane.selected_path.clone() else {
            return Err("Select a file or folder to copy.".to_string());
        };
        let Some(node) = pane.tree.as_ref().and_then(|tree| tree.find_by_path(&path)) else {
            return Err("Selection is no longer in the scan.".to_string());
        };
        let rel = ui::rel_within_root(&path).join("/");
        let is_dir = node.is_dir;
        let rules = rsyncstat_plan::rules_from_patterns(
            &self.files_include,
            self.include_options,
            &self.files_exclude,
            self.exclude_options,
            self.use_preset_excludes,
        );
        let direction = match from {
            ActivePane::Source => rsyncstat_plan::CopyDirection::AToB,
            ActivePane::Target => rsyncstat_plan::CopyDirection::BToA,
        };
        let label = match from {
            ActivePane::Source => "source → target",
            ActivePane::Target => "target → source",
        };
        let plan =
            rsyncstat_plan::plan_subset(source_tree, target_tree, &rules, &rel, is_dir, direction);
        if plan.copy_count() == 0 {
            if node.excluded {
                return Err("Selection is excluded by the current filters.".to_string());
            }
            return Err(format!("Nothing to copy {label} for this selection."));
        }
        Ok(copy_queue::QueuedCopy {
            plan,
            verb: format!("Copying {label}"),
        })
    }

    fn enqueue_copy(&mut self, job: copy_queue::QueuedCopy) {
        if self.syncing {
            let waiting = self.copy_queue.push(job);
            let suffix = if waiting == 1 {
                String::new()
            } else {
                format!(" ({waiting} waiting)")
            };
            self.sync_status =
                format!("Queued selection copy{suffix}. Current copy still running…");
            return;
        }
        self.begin_sync(job.plan, &job.verb);
    }

    fn queue_suffix(&self) -> String {
        if self.copy_queue.is_empty() {
            String::new()
        } else {
            format!(" (+{} queued)", self.copy_queue.len())
        }
    }

    fn start_next_queued_copy(&mut self) {
        let Some(next) = self.copy_queue.pop() else {
            return;
        };
        self.begin_sync(next.plan, &next.verb);
    }

    fn begin_sync(&mut self, plan: SyncPlan, verb: &str) {
        let (Some(root_a), Some(root_b)) = (self.source.root.clone(), self.target.root.clone())
        else {
            self.sync_status = "Choose both folders before syncing.".to_string();
            self.transfer.finish();
            return;
        };
        if let Some(cancel) = self.sync_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.sync_cancel = Some(Arc::clone(&cancel));
        self.syncing = true;
        self.sync_stop_requested = false;
        let plan_bytes = plan.copy_bytes();
        if self.transfer.is_active() {
            self.transfer.continue_with(plan_bytes);
        } else {
            self.transfer.begin(plan_bytes);
        }
        self.dest_refresh_at = Some(Instant::now() + DEST_REFRESH_EVERY);
        self.recovery_lines.clear();
        self.mismatched_files.clear();
        let (tx, rx) = unbounded();
        self.sync_rx = Some(rx);
        self.sync_status = format!(
            "{verb} {} files ({})…",
            plan.copy_count(),
            format_bytes(plan.copy_bytes())
        );
        rsyncstat_exec::spawn_sync(
            root_a,
            root_b,
            plan,
            cancel,
            rsyncstat_exec::mismatch_list_path(),
            tx,
        );
    }

    pub(super) fn selection_copy_enabled(&self, pane: ActivePane) -> bool {
        if !self.folders_idle() {
            return false;
        }
        if self.source.tree.is_none()
            || self.target.tree.is_none()
            || self.source.root.is_none()
            || self.target.root.is_none()
        {
            return false;
        }
        self.pane(pane).selected_path.is_some()
    }

    pub(super) fn stop_sync(&mut self) {
        let Some(cancel) = &self.sync_cancel else {
            return;
        };
        cancel.store(true, Ordering::Relaxed);
        self.sync_stop_requested = true;
        self.copy_queue.clear();
        self.sync_status = "Stopping after the current file…".to_string();
    }

    pub(super) fn poll_sync(&mut self) -> bool {
        let Some(rx) = self.sync_rx.take() else {
            return false;
        };
        let mut keep = true;
        let mut active = false;
        loop {
            match rx.try_recv() {
                Ok(SyncEvent::Progress(progress)) => {
                    active = true;
                    self.transfer.apply(&progress);
                    self.sync_status = format!(
                        "Syncing {}/{} — {}{}",
                        progress.file_index,
                        progress.file_count,
                        progress.rel,
                        self.queue_suffix()
                    );
                }
                Ok(SyncEvent::Log(line)) => {
                    active = true;
                    self.sync_status = line.clone();
                    self.push_recovery(line);
                }
                Ok(SyncEvent::Finished(report)) => {
                    active = true;
                    keep = false;
                    self.syncing = false;
                    self.sync_cancel = None;
                    let stopped = report.stopped || self.sync_stop_requested;
                    self.sync_stop_requested = false;
                    let failed = if report.errors.is_empty() {
                        String::new()
                    } else {
                        let detail = report
                            .errors
                            .first()
                            .map(|err| format!(" {} {}: {}.", err.direction, err.rel, err.message))
                            .unwrap_or_default();
                        format!(" {} still failing.{detail}", report.errors.len())
                    };
                    let recovered = if report.recovered > 0 {
                        format!(" Recovered {} on retry.", report.recovered)
                    } else {
                        String::new()
                    };
                    let rescan = if report.copied > 0 {
                        " Rescanning both folders."
                    } else {
                        ""
                    };
                    let skipped = if report.skipped > 0 {
                        format!(" Skipped {} with the same hash.", report.skipped)
                    } else {
                        String::new()
                    };
                    let mismatched = if report.mismatched.is_empty() {
                        String::new()
                    } else {
                        format!(
                            " {} differed and were not overwritten.",
                            report.mismatched.len()
                        )
                    };
                    self.mismatched_files = report.mismatched.clone();
                    let had_queued = !self.copy_queue.is_empty();
                    self.sync_status = if stopped {
                        format!(
                            "Sync stopped — {} files, {}.{skipped}{mismatched}{rescan} Run sync to copy what is left.",
                            report.copied,
                            format_bytes(report.bytes),
                        )
                    } else {
                        format!(
                            "Sync finished — {} files, {}.{recovered}{skipped}{mismatched}{failed}{rescan}",
                            report.copied,
                            format_bytes(report.bytes),
                        )
                    };
                    if report.copied > 0 {
                        self.rescan_open_folders();
                    }
                    if !stopped && had_queued {
                        self.transfer.note_copied(report.bytes);
                        self.start_next_queued_copy();
                    } else {
                        self.transfer.finish();
                    }
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.syncing = false;
                    self.sync_cancel = None;
                    self.transfer.finish();
                    self.sync_status = if self.sync_stop_requested {
                        "Sync stopped. Run sync to copy what is left.".to_string()
                    } else {
                        "Sync stopped before it finished. Run sync again to retry.".to_string()
                    };
                    self.sync_stop_requested = false;
                    keep = false;
                    break;
                }
            }
        }
        if keep {
            self.sync_rx = Some(rx);
        }
        active || self.syncing
    }

    pub(super) fn content_diff(&self) -> Option<rsyncstat_plan::DirectoryDiff> {
        if self.source.scanning || self.target.scanning {
            return None;
        }
        Some(rsyncstat_plan::directory_diff(
            self.source.tree.as_ref()?,
            self.target.tree.as_ref()?,
        ))
    }

    pub(super) fn pane_space_tiles(&self, pane: ActivePane) -> Vec<volume::SpaceTile> {
        let other = match pane {
            ActivePane::Source => ActivePane::Target,
            ActivePane::Target => ActivePane::Source,
        };
        let mut tiles = volume::space_tiles(self.pane(pane).volume, self.pane(other).volume, true);
        let both_drives = self.source.volume.is_some() && self.target.volume.is_some();
        if !both_drives && !self.source.scanning && !self.target.scanning {
            if let (Some(this), Some(that)) = (
                self.pane(pane).tree.as_ref(),
                self.pane(other).tree.as_ref(),
            ) {
                let gap = that.total_size().saturating_sub(this.total_size());
                if gap > 0 {
                    tiles.push(volume::SpaceTile::ContentGap(gap));
                }
            }
        }
        tiles
    }
}
