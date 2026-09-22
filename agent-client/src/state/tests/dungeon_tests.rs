use super::*;

#[test]
fn a_sighted_chest_is_approached_from_a_cell_a_path_can_reach() {
    let (mut s, dungeon, _rx) = cluttered_dungeon_state();
    let depth = in_the_chest_room(&mut s, &dungeon);
    let floor = dungeon.passability_floor(depth);

    let chests = s.chests_in_sight();
    assert!(
        chests
            .iter()
            .any(|c| c.kind == crate::dungeon::ChestKind::Treasure),
        "the chest room should show its treasure chest"
    );
    assert!(
        chests.len() > 1,
        "the chest room also holds a clutter chest"
    );
    for chest in chests {
        let a = chest.approach;
        assert!(
            s.world_cache.read().unwrap().is_walkable(a.x, a.z, floor),
            "{:?} is approached from a sealed cell",
            chest.kind
        );
        assert!(
            s.find_path_to(a.x, a.z, floor).found,
            "{:?} has no route to its approach cell",
            chest.kind
        );
    }
}

#[test]
fn floor_maps_show_landmarks_and_reachable_coordinates() {
    let (mut s, _crypt, _rx) = dungeon_state();
    let mut orientations = std::collections::HashSet::new();

    for def in onlinerpg_shared::dungeon::entrances() {
        let dungeon = s
            .world_cache
            .read()
            .unwrap()
            .dungeon_by_id(&def.id)
            .expect("registered dungeon");

        // Open doors so only permanent obstacles limit reachability.
        {
            let mut cache = s.world_cache.write().unwrap();
            for depth in 1..=dungeon.max_depth() {
                for door in dungeon.closed_doors(depth, &HashSet::new()) {
                    cache.set_dungeon_door(&dungeon.id, depth, door.door_id, true);
                }
            }
        }

        for depth in 1..=dungeon.max_depth() {
            let layout = &dungeon.layouts()[depth as usize - 1];
            orientations.insert(layout.up_shaft.reversed);
            let floor = dungeon.passability_floor(depth);
            let middle = layout.stand_cell(layout.rooms[0].center());
            stand_at(&mut s, &dungeon, depth, middle);

            let line = s.format_dungeon_state().expect("underground state line");
            let where_ = format!("{} floor {depth}", dungeon.id);
            let labels: Vec<_> = line
                .lines()
                .find_map(|l| l.strip_prefix("Rooms on this floor: "))
                .unwrap()
                .split(" · ")
                .collect();
            assert_eq!(labels.len(), layout.rooms.len(), "{where_}");
            let up = layout.up_shaft.exit_cell();
            let down = layout.down_shaft.map(|shaft| shaft.entry_cell());
            let way =
                |lift: bool, to: &str| format!("[{} {to}]", if lift { "lift" } else { "stairs" });
            let up_tag = way(layout.up_shaft.lift, "up");
            let down_tag = way(layout.down_shaft.is_some_and(|s| s.lift), "down");
            for (room, label) in layout.rooms.iter().zip(labels) {
                let inside = |(x, z)| room.contains(x, z);
                assert_eq!(label.contains(&up_tag), inside(up), "{where_}: {label}");
                assert_eq!(
                    label.contains(&down_tag),
                    down.is_some_and(inside),
                    "{where_}: {label}"
                );
                assert_eq!(
                    label.contains("[great chest]"),
                    layout.chest.is_some_and(inside),
                    "{where_}: {label}"
                );
            }
            let named = coordinates_in(&line);
            assert!(
                named.len() > layout.rooms.len(),
                "{where_} should name every room plus the stairs, got {named:?}"
            );
            for (x, z) in named {
                let p = Position { x, y: 0.0, z };
                let cell = world_to_cell(&dungeon.entrance, x, z);
                let centre = cell_center(&dungeon.entrance, depth, cell);
                assert_eq!(
                    (centre.x, centre.z),
                    (x, z),
                    "{where_} prints ({x}, {z}), which reads back as the cell \
                         centred on ({}, {})\n{line}",
                    centre.x,
                    centre.z
                );
                assert!(
                    s.world_cache.read().unwrap().is_walkable(p.x, p.z, floor),
                    "{where_} points the agent at ({x}, {z}), which is solid rock\n{line}"
                );
                // A shaft's interior is carved but walled off from this
                // floor, so walkable is not enough — the goal has to be
                // routable too.
                assert!(
                    s.find_path_to(x, z, floor).found,
                    "{where_} points the agent at ({x}, {z}), which no route \
                         reaches\n{line}"
                );
            }
        }
    }

    assert_eq!(
        orientations.len(),
        2,
        "sample covers only one shaft orientation, so it cannot catch an \
             entry/exit mix-up"
    );
}

/// Breakables are offered off the live passability the same way chests
/// are, and a smashed one drops out of the listing.
#[tokio::test]
async fn a_smashed_prop_stops_being_offered() {
    let (mut s, dungeon, _rx) = cluttered_dungeon_state();
    let depth = in_the_chest_room(&mut s, &dungeon);
    let floor = dungeon.passability_floor(depth);
    let prop = s
        .breakables_in_sight()
        .first()
        .copied()
        .expect("the chest room holds breakable clutter");
    assert!(
        s.find_path_to(prop.approach.x, prop.approach.z, floor)
            .found,
        "a prop is offered with a cell we can route to"
    );

    s.push_event(ServerMessage::DungeonPropBroken {
        entrance_id: dungeon.id.clone(),
        depth,
        prop_id: prop.prop_id,
        player_id: 1.into(),
    });
    assert!(!s
        .breakables_in_sight()
        .iter()
        .any(|b| b.prop_id == prop.prop_id));
}

/// A clutter prop is marked opened before the server answers, because an
/// already-claimed one answers with silence. A rejection says it never
/// opened, so the mark has to come back off — otherwise a chest the agent
/// merely stood too far from is invisible for the rest of the floor.
#[tokio::test]
async fn a_rejected_prop_open_becomes_visible_again() {
    let (mut s, dungeon, _rx) = cluttered_dungeon_state();
    let depth = in_the_chest_room(&mut s, &dungeon);
    let prop = match s
        .chests_in_sight()
        .into_iter()
        .find(|c| matches!(c.kind, crate::dungeon::ChestKind::Prop(_)))
        .expect("the chest room holds a clutter chest")
        .kind
    {
        crate::dungeon::ChestKind::Prop(id) => id,
        _ => unreachable!(),
    };

    s.chest_open_sent(&dungeon.id, depth, crate::dungeon::ChestKind::Prop(prop));
    assert!(
        !s.chests_in_sight()
            .iter()
            .any(|c| c.kind == crate::dungeon::ChestKind::Prop(prop)),
        "a sent open hides the chest so we stop targeting it"
    );

    s.push_event(ServerMessage::InteractionRejected {
        reason: "Too far from the chest".to_string(),
    });
    assert!(
        s.chests_in_sight()
            .iter()
            .any(|c| c.kind == crate::dungeon::ChestKind::Prop(prop)),
        "a refused open leaves the chest there to try again"
    );
}

/// An emptied treasure chest still stands there, so it keeps showing — but
/// the line says it has nothing left, or the agent walks back to it all
/// night for the same refusal.
#[tokio::test]
async fn an_emptied_treasure_chest_says_so() {
    let (mut s, dungeon, _rx) = dungeon_state();
    let depth = in_the_chest_room(&mut s, &dungeon);
    assert!(!s.format_world_state().contains("refills at nightfall"));

    s.chest_open_sent(&dungeon.id, depth, crate::dungeon::ChestKind::Treasure);
    s.push_event(ServerMessage::InteractionRejected {
        reason: "The chest is empty (it refills at nightfall)".to_string(),
    });

    let world = s.format_world_state();
    assert!(
        world.contains("a great chest standing alone")
            && world.contains("you emptied it; it refills at nightfall"),
        "{world}"
    );
}

/// Registering the dungeon is all the shared A* needs to walk the entrance
/// stairwell: a path from the surface to floor 1 must exist and end there.
#[test]
fn a_path_leads_from_the_entrance_down_to_the_first_floor() {
    let (s, dungeon, _rx) = dungeon_state();
    let landing = dungeon.arrival_position(1).unwrap();
    let floor = dungeon.passability_floor(1);

    let path = s.find_path_to(landing.x, landing.z, floor);

    assert!(path.found, "no route from the entrance down to floor 1");
    assert_eq!(path.waypoints.last().map(|w| w.floor), Some(floor));
}

#[test]
fn opening_a_door_reopens_the_route_behind_it() {
    let (mut s, dungeon, _rx) = dungeon_state();
    let landing = dungeon.arrival_position(1).unwrap();
    s.self_player.as_mut().unwrap().position = landing;
    s.self_floor_level = -1;

    let below = dungeon.arrival_position(2).unwrap();
    let goal_floor = dungeon.passability_floor(2);
    assert!(
        !s.find_path_to(below.x, below.z, goal_floor).found,
        "floor 1's stairs down are supposed to start sealed"
    );

    let doors = dungeon.closed_doors(1, &HashSet::new());
    assert!(!doors.is_empty());
    {
        let mut cache = s.world_cache.write().unwrap();
        for door in doors {
            cache.set_dungeon_door(&dungeon.id, 1, door.door_id, true);
        }
    }

    assert!(
        s.find_path_to(below.x, below.z, goal_floor).found,
        "the way down stayed sealed after opening floor 1's doors"
    );
}

#[test]
fn the_great_chest_is_pointed_out_from_just_outside_its_room() {
    let (mut s, dungeon, _rx) = cluttered_dungeon_state();
    let depth = in_the_chest_room(&mut s, &dungeon);
    assert!(s.great_chest_out_of_sight(&s.chests_in_sight()).is_none());

    let layout = dungeon.layouts().last().unwrap();
    let cell = layout.chest.unwrap();
    let room = layout.room_at(cell.0, cell.1).unwrap();
    let outside = [
        (room.x - 1, cell.1),
        (room.x + room.w, cell.1),
        (cell.0, room.z - 1),
        (cell.0, room.z + room.d),
    ]
    .into_iter()
    .find(|c| layout.room_at(c.0, c.1).is_none())
    .expect("a cell beside the chest room lies outside every room");
    stand_at(&mut s, &dungeon, depth, outside);

    let (chest, _) = s.great_chest_out_of_sight(&[]).expect("the chest is near");
    assert_eq!(Some(chest), dungeon.treasure_chest_at(depth));
}

/// The chest's one-open-per-character and the dungeon reset both key off the
/// server's `night_epoch`, and only players underground when it turns are
/// sent `DungeonReset`. Mirroring the epoch off the clock is what lets a
/// worker waiting on the surface know the chest has refilled.
#[test]
fn nightfall_refills_the_chest_for_anyone_watching_the_clock() {
    use onlinerpg_shared::celestial::get_solar_daylight_window;
    use onlinerpg_shared::GameDateTime;

    let (mut s, dungeon, _rx) = dungeon_state();
    let me = PlayerId::from(1);
    s.self_player_id = Some(me);

    let at = |hour: u8| GameDateTime {
        year: 1,
        month: 6,
        day: 10,
        hour,
        minute: 0,
    };
    // Whole hours either side of the boundary, since the epoch turns on the
    // fractional sunset hour and the clock we send reads in whole ones.
    let sunset = get_solar_daylight_window(6, 10).sunset_hour;
    assert!(
        (1.0..23.0).contains(&sunset),
        "this date needs a sunset inside the day to straddle"
    );
    let (before, after) = (sunset.floor() as u8 - 1, sunset.ceil() as u8);

    let sync = |s: &mut SharedState, hour: u8| {
        s.push_event(ServerMessage::GameTimeSync {
            datetime: at(hour),
            is_night: f64::from(hour) >= sunset,
        });
    };

    sync(&mut s, before);
    s.push_event(ServerMessage::DungeonChestOpened {
        entrance_id: dungeon.id.clone(),
        player_id: me,
        item_def_ids: Vec::new(),
        gold: 0,
    });
    assert!(s.treasure_chest_spent(&dungeon.id));

    // Same side of sunset: the chest still owes us nothing.
    sync(&mut s, before);
    assert!(s.treasure_chest_spent(&dungeon.id));

    sync(&mut s, after);
    assert!(
        !s.treasure_chest_spent(&dungeon.id),
        "sunset turned the epoch, so the chest has refilled"
    );
}

/// The server's own word for the same thing, for a worker that was still
/// underground when the sweep came through.
#[test]
fn the_reset_message_refills_the_chest_too() {
    let (mut s, dungeon, _rx) = dungeon_state();
    let me = PlayerId::from(1);
    s.self_player_id = Some(me);
    s.push_event(ServerMessage::DungeonChestOpened {
        entrance_id: dungeon.id.clone(),
        player_id: me,
        item_def_ids: Vec::new(),
        gold: 0,
    });
    assert!(s.treasure_chest_spent(&dungeon.id));

    s.push_event(ServerMessage::DungeonReset);
    assert!(!s.treasure_chest_spent(&dungeon.id));
}

/// The chest is a 1x1 collision pillar, so its own cell is a goal no path can
/// arrive at. Walking at it stopped short of the chamber in every dungeon
/// whose layout did not happen to drop the partial path inside the room —
/// which read from the outside as a chest the worker simply never opened.
#[test]
fn the_chest_is_approached_from_a_cell_a_path_can_reach() {
    for (x, z) in [
        (-1450.0f32, 4720.0f32),
        (-1616.0, 4918.0),
        (-1785.2, 5072.3),
    ] {
        let (mut s, dungeon, _rx) = dungeon_state_at(x, z);
        let depth = dungeon.max_depth();
        let chest = dungeon
            .treasure_position()
            .expect("a chest on the last floor");
        let spot = dungeon.treasure_approach().expect("and a way up to it");
        assert_ne!(
            (spot.x, spot.z),
            (chest.x, chest.z),
            "{}: the chest's own cell is sealed",
            dungeon.name
        );

        let floor = dungeon.passability_floor(depth);
        assert!(
            !s.world_cache
                .read()
                .unwrap()
                .is_walkable(chest.x, chest.z, floor),
            "{}: the chest cell would be walkable, so this test proves nothing",
            dungeon.name
        );
        assert!(
            s.world_cache
                .read()
                .unwrap()
                .is_walkable(spot.x, spot.z, floor),
            "{}: the approach cell is not standable",
            dungeon.name
        );
        // And it is beside the chest, not merely somewhere on the floor: the
        // sighting that turns the walk into an open is room-scoped.
        stand_at(
            &mut s,
            &dungeon,
            depth,
            onlinerpg_shared::dungeon::world_to_cell(&dungeon.entrance, spot.x, spot.z),
        );
        assert!(
            s.chests_in_sight()
                .iter()
                .any(|c| c.kind == crate::dungeon::ChestKind::Treasure),
            "{}: standing on the approach must put the chest in sight",
            dungeon.name
        );
    }
}

/// The interest set drops a door the moment we are a floor away, and the
/// message for that is `is_open: None`. Reading it as shut meant every door
/// we had opened on the way down was sealed again on the way back up — the
/// climb targets the floor above's arrival landing, which sits behind that
/// floor's door, and the mover only opens doors on the floor it stands on.
#[test]
fn a_door_leaving_interest_keeps_the_state_it_was_last_seen_in() {
    use onlinerpg_shared::dungeon::{interior_doors, world_to_cell};
    let (mut s, dungeon, _rx) = dungeon_state_at(-1064.0, 4248.0);
    let door = interior_doors(&dungeon.layouts()[12])
        .into_iter()
        .next()
        .expect("floor 13 has a door");
    let state = |is_open| ServerMessage::DoorState {
        door: onlinerpg_shared::door::DoorId::dungeon(&dungeon.id, 13, door.door_id).to_string(),
        is_open,
    };
    s.push_event(state(Some(true)));
    s.push_event(state(None));
    assert!(
        s.world_cache
            .read()
            .unwrap()
            .open_dungeon_doors(&dungeon.id, 13)
            .contains(&door.door_id),
        "leaving range is not the door shutting"
    );

    // From floor 14, the climb to 13's landing routes through that door.
    let cell = world_to_cell(&dungeon.entrance, -1072.5, 4218.5);
    stand_at(&mut s, &dungeon, 14, cell);
    let goal = dungeon.arrival_position(13).unwrap();
    assert!(
        s.find_path_to(goal.x, goal.z, dungeon.passability_floor(13))
            .found,
        "the way back up to 13 is open"
    );

    s.push_event(state(Some(false)));
    assert!(
        !s.find_path_to(goal.x, goal.z, dungeon.passability_floor(13))
            .found,
        "a door the server says is shut still seals it"
    );
}
