use super::*;

fn tab(state: &Snapshot, id: PlaylistId) -> &TabSnapshot {
    state.tabs.iter().find(|tab| tab.id == id).unwrap()
}

fn insert(player: &Player, id: PlaylistId, uri: &str) -> io::Result<EntryId> {
    player.apply(Command::Insert {
        tab: id,
        at: None,
        tracks: vec![ddb_playlist::uri_track(uri)],
    })?;
    Ok(tab(&player.snapshot(), id).entries[0].id)
}

#[test]
fn checked_tab_rename_is_exact_nonactive_and_noop_preserves_undo() -> io::Result<()> {
    let player = Player::new();
    let control: &dyn Control = &player;
    let target = player.create_tab("Same title")?;
    let other = player.create_tab("Same title")?;
    let target_entry = insert(&player, target, "same.flac")?;
    let other_entry = insert(&player, other, "same.flac")?;
    player.apply(Command::PlayEntry(other_entry))?;
    player.enqueue(&[target_entry, other_entry, target_entry])?;
    let initial = control.snapshot();
    let revision = tab(&initial, target).revision;
    for invalid in [String::new(), " ".into(), "bad\n".into(), "é".repeat(129)] {
        assert!(control
            .rename_playlist_matching(target, revision, invalid)
            .is_err());
        assert_eq!(control.snapshot(), initial);
    }
    let undo = player.lock().undo.len();
    control.rename_playlist_matching(target, revision, "   Écoute   ".into())?;
    let renamed = control.snapshot();
    assert_eq!(renamed.active, Some(other));
    assert_eq!(tab(&renamed, target).title, "Écoute");
    assert_eq!(tab(&renamed, target).revision, revision + 1);
    assert_eq!(tab(&renamed, other), tab(&initial, other));
    assert_eq!(renamed.playhead, initial.playhead);
    assert_eq!(renamed.queue, initial.queue);
    assert_eq!(player.lock().undo.len(), undo + 1);

    // Neither action may accept a dialog captured before a title change.
    assert!(control
        .rename_playlist_matching(target, revision, "Stale".into())
        .is_err());
    assert!(control
        .close_playlist_matching(target, revision, true)
        .is_err());
    control.rename_playlist_matching(target, revision + 1, " Écoute ".into())?;
    assert_eq!(control.snapshot(), renamed);
    assert_eq!(player.lock().undo.len(), undo + 1);
    player.apply(Command::Undo)?;
    let restored = control.snapshot();
    assert_eq!(tab(&restored, target).title, "Same title");
    assert_eq!(restored.active, Some(other));
    assert_eq!(restored.playhead, initial.playhead);
    assert_eq!(restored.queue, initial.queue);
    Ok(())
}

#[test]
fn checked_tab_close_requires_explicit_discard_and_preserves_live_transport() -> io::Result<()> {
    let player = Player::new();
    let control: &dyn Control = &player;
    let target = control.snapshot().active.unwrap();
    let active_entry = insert(&player, target, "same.flac")?;
    let peer = player.create_tab("Visible other")?;
    let queued = insert(&player, peer, "same.flac")?;
    player.apply(Command::PlayEntry(active_entry))?;
    let epoch = control.snapshot().playhead.epoch;
    assert!(player.report_ready(epoch, 44_100, Some(441_000), true));
    player.apply(Command::Select {
        tab: peer,
        entries: vec![queued],
    })?;
    player.enqueue(&[active_entry, queued, active_entry])?;
    let before = control.snapshot();
    let rev = tab(&before, target).revision;
    assert_eq!(before.active, Some(peer));
    assert_eq!(before.queue.as_ref(), &[active_entry, queued, active_entry]);
    assert!(control.close_playlist_matching(target, rev, false).is_err());
    assert_eq!(control.snapshot(), before);
    control.close_playlist_matching(target, rev, true)?;
    let after = control.snapshot();
    assert!(after.tabs.iter().all(|row| row.id != target));
    assert_eq!(after.active, Some(peer));
    assert_eq!(tab(&after, peer), tab(&before, peer));
    assert_eq!(after.playhead, before.playhead);
    assert_eq!(after.playing, before.playing);
    assert_eq!(after.queue.as_ref(), &[queued]);
    assert!(control.close_playlist_matching(target, rev, true).is_err());
    assert_eq!(control.snapshot(), after);
    // The peer has the same URI, but only its exact live ID can play next.
    player.apply(Command::Next)?;
    let next = control.snapshot();
    assert_eq!(next.playhead.entry, Some(queued));
    assert!(next.queue.is_empty());
    Ok(())
}

#[test]
fn checked_tab_actions_keep_locked_smart_and_last_tab_rules() -> io::Result<()> {
    let player = Player::new();
    let control: &dyn Control = &player;
    let locked = control.snapshot().active.unwrap();
    player.set_playlist_rules(locked, true, false)?;
    let old = control.snapshot();
    let old_rev = tab(&old, locked).revision;
    assert!(control
        .rename_playlist_matching(locked, old_rev, "No".into())
        .is_err());
    assert_eq!(control.snapshot(), old);
    control.close_playlist_matching(locked, old_rev, false)?;
    let fallback = control.snapshot().active.unwrap();
    assert_ne!(locked, fallback);
    assert_eq!(tab(&control.snapshot(), fallback).title, "Default");

    let definition = crate::smart_playlist::Definition::new("Dynamic", "genre HAS \"Jazz\"")?;
    let smart = player.create_smart_tab(definition)?;
    let mut input = ddb_playlist::uri_track("jazz.flac");
    input.tags.insert("genre".into(), vec!["Jazz".into()]);
    let token = player.smart_tab(smart).unwrap().token;
    player.refresh_smart_tab(&token, 1, &[Arc::new(input)])?;
    let projected = control.snapshot();
    let live = &tab(&projected, smart).entries[0];
    let rev = tab(&projected, smart).revision;
    assert!(control
        .rename_playlist_matching(smart, rev, "No".into())
        .is_err());
    player.apply(Command::PlayEntry(live.id))?;
    let epoch = control.snapshot().playhead.epoch;
    assert!(player.report_ready(epoch, 44_100, None, true));
    for expected in [PlaybackStatus::Playing, PlaybackStatus::Paused] {
        if expected == PlaybackStatus::Paused {
            player.apply(Command::Pause)?;
        }
        let playing = control.snapshot();
        assert_eq!(playing.playhead.status, expected);
        assert!(control.close_playlist_matching(smart, rev, true).is_err());
        assert_eq!(control.snapshot(), playing);
    }
    player.apply(Command::Stop)?;
    control.close_playlist_matching(smart, rev, false)?;
    assert_eq!(control.snapshot().active, Some(fallback));
    assert_eq!(control.snapshot().playhead.status, PlaybackStatus::Stopped);
    Ok(())
}
