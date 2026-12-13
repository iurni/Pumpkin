#[allow(clippy::wildcard_imports)]
use super::*;
use crate::item::registry::should_try_block_placement;
use pumpkin_data::block_properties::BlockProperties;

impl JavaClient {
    #[allow(clippy::too_many_lines)]
    pub fn handle_use_item_on(
        &self,
        player: &Arc<Player>,
        use_item_on: &SUseItemOn,
        server: &Arc<Server>,
    ) -> Result<(), BlockPlacingError> {
        if !player.has_client_loaded() {
            return Ok(());
        }
        player.update_last_action_time();
        self.update_sequence(use_item_on.sequence.0);

        let position = use_item_on.position;
        let cursor_pos = use_item_on.cursor_pos;

        let mut should_try_decrement = false;
        let mut force_hand_sync = false;

        if !player.can_interact_with_block_at(&position, 1.0) {
            // TODO: maybe log?
            return Err(BlockPlacingError::BlockOutOfReach);
        }

        let Ok(face) = BlockDirection::try_from(use_item_on.face.0) else {
            return Err(BlockPlacingError::InvalidBlockFace);
        };

        let Ok(hand) = Hand::from_packet_id(use_item_on.hand.0) else {
            return Err(BlockPlacingError::InvalidHand);
        };

        if player.gamemode.load() == GameMode::Spectator {
            let entity = &player.get_entity();
            let world = entity.world.load_full();
            let block = world.get_block(&position);

            let event = PlayerInteractEvent::new(
                player,
                InteractAction::RightClickBlock,
                block,
                Some(position),
                Some(face),
                hand,
            );

            send_cancellable_blocking! {{
                server;
                event;
                'cancelled: {
                    let state_id = world.get_block_state_id(&position);
                    player.try_send_client_packet(&CBlockUpdate::new(
                        position,
                        VarInt(i32::from(state_id.as_u16())),
                    ));
                    return Ok(());
                }
            }}

            if let Some(factory) = server
                .block_registry
                .get_screen_handler_factory(block, player, &position, server, &world)
            {
                player.open_handled_screen(factory.as_ref(), Some(position));
            }
            return Ok(());
        }

        let inventory = player.inventory();
        let held_item = inventory.held_item();
        let off_hand_item = inventory.off_hand_item();
        let held_item_empty = held_item.is_empty();
        let off_hand_item_empty = off_hand_item.is_empty();

        let mut item = inventory.get_stack_in_hand(hand);
        let before = item.clone();
        let item_id = item.item.id;
        player.increment_stat(StatisticCategory::Used, item_id as i32, 1);

        let entity = &player.get_entity();
        let world = entity.world.load_full();
        let block = world.get_block(&position);

        let event = PlayerInteractEvent::new(
            player,
            InteractAction::RightClickBlock,
            block,
            Some(position),
            Some(face),
            hand,
        );

        send_cancellable_blocking! {{
            server;
            event;
            'cancelled: {
                let state_id = world.get_block_state_id(&position);
                player.try_send_client_packet(&CBlockUpdate::new(
                    position,
                    VarInt(i32::from(state_id.as_u16())),
                ));
                return Ok(());
            }
        }}

        let equipment_slot = if matches!(hand, Hand::Right) {
            EquipmentSlot::MAIN_HAND
        } else {
            EquipmentSlot::OFF_HAND
        };

        let slot_index = if matches!(hand, Hand::Right) {
            inventory.get_selected_slot() as usize
        } else {
            PlayerInventory::OFF_HAND_SLOT
        };

        let sneaking = player.get_entity().is_sneaking();

        // Code based on the java class ServerPlayerInteractionManager
        if !(sneaking && (!held_item_empty || !off_hand_item_empty)) {
            let result = Self::call_use_item_on(
                player,
                &position,
                &cursor_pos,
                face,
                &mut item,
                &equipment_slot,
                &world,
                block,
                server,
            );
            if result.consumes_action() {
                trigger_item_used_on_block_advancement(player, &world, &position, block, &before);
                let item_unchanged = item.are_equal(&before);
        sync_used_hand_item(player, hand, slot_index, &before, item.clone());
        if force_hand_sync && item_unchanged {
            player.sync_hand_slot(slot_index, item);
        }

                if matches!(result, BlockActionResult::SuccessServer) {
                    player.swing_hand(hand, true);
                }
                return Ok(());
            }
        }

        if item.is_empty() {
            // TODO item cool down
            // If the hand is empty we stop here
            return Ok(());
        }

        let item_result = server
            .item_registry
            .use_on_block(&mut item, player, position, face, cursor_pos, block, server);

        if should_try_block_placement(&item_result) {
            // Check if the item is a block, because not every item can be placed :D
            let item_id = item.item.id;
            if let Some(block) = Block::from_item_id(item_id) {
                should_try_decrement =
                    Self::run_is_block_place(player, block, server, use_item_on, position, face)?;
                if !should_try_decrement {
                    force_hand_sync = true;
                    if item.get_data_component::<ConsumableImpl>().is_some() {
                        // Vanilla BlockItem.useOn falls back to Item.use when placement fails.
                        Self::prepare_block_item_consumption(player, hand, &mut item, server);
                    }
                }
            }
        }

        if should_try_decrement {
            // TODO: Config
            // Decrease block count
            if player.gamemode.load() != GameMode::Creative {
                item.decrement(1);
            }
        }

        if item_result.consumes_action() || !item.are_equal(&before) {
            trigger_item_used_on_block_advancement(player, &world, &position, block, &before);
        }

        if matches!(item_result, BlockActionResult::SuccessServer) {
            player.swing_hand(hand, true);
        }

        let item_unchanged = item.are_equal(&before);
        sync_used_hand_item(player, hand, slot_index, &before, item.clone());
        if force_hand_sync && item_unchanged {
            player.sync_hand_slot(slot_index, item);
        }

        Ok(())
    }

    #[expect(clippy::too_many_arguments)]
    fn call_use_item_on(
        player: &Arc<Player>,
        position: &BlockPos,
        cursor_pos: &Vector3<f32>,
        face: BlockDirection,
        held_item: &mut ItemStack,
        equipment_slot: &EquipmentSlot,
        world: &Arc<World>,
        block: &Block,
        server: &Arc<Server>,
    ) -> BlockActionResult {
        let result = server.block_registry.use_with_item(
            block,
            player,
            position,
            &BlockHitResult {
                face: &face,
                cursor_pos,
            },
            held_item,
            equipment_slot,
            server,
            world,
        );

        if result.consumes_action() {
            return result;
        }

        if matches!(result, BlockActionResult::PassToDefaultBlockAction)
            && equipment_slot == &EquipmentSlot::MAIN_HAND
        {
            let result = server.block_registry.on_use(
                block,
                player,
                position,
                &BlockHitResult {
                    face: &face,
                    cursor_pos,
                },
                server,
                world,
            );

            if result.consumes_action() {
                return result;
            }
        }

        BlockActionResult::Pass
    }

    fn run_is_block_place(
        player: &Arc<Player>,
        block: &'static Block,
        server: &Arc<Server>,
        use_item_on: &SUseItemOn,
        location: BlockPos,
        face: BlockDirection,
    ) -> Result<bool, BlockPlacingError> {
        match server
            .block_registry
            .place_block(player, block, server, use_item_on, location, face)
        {
            Ok(Some((final_block_pos, new_state))) => {
                player.try_send_client_packet(&CBlockUpdate::new(
                    final_block_pos,
                    VarInt(i32::from(new_state.as_u16())),
                ));
                Ok(true)
            }
            Ok(None) => {
                let world = player.world();
                resync_failed_block_place(player, &world, location, face);
                Ok(false)
            }
            Err(crate::block::registry::BlockPlacingError::InvalidGamemode) => {
                Err(BlockPlacingError::InvalidGamemode)
            }
            Err(crate::block::registry::BlockPlacingError::BlockOutOfWorld) => {
                Err(BlockPlacingError::BlockOutOfWorld)
            }
        }
    }
}

fn resync_failed_block_place(
    player: &Player,
    world: &World,
    location: BlockPos,
    face: BlockDirection,
) {
    let adjacent = location.offset(face.to_offset());
    for pos in [location, adjacent] {
        if pos.0.y < world.get_bottom_y() || pos.0.y > world.get_top_y() {
            continue;
        }
        let state_id = world.get_block_state_id(&pos);
        player.try_send_client_packet(&CBlockUpdate::new(
            pos,
            VarInt(i32::from(state_id.as_u16())),
        ));
    }
}

fn trigger_item_used_on_block_advancement(
    player: &Player,
    world: &World,
    position: &BlockPos,
    block: &Block,
    used_item: &ItemStack,
) {
    let state = pumpkin_data::block_properties::CopperBulbLikeProperties::handles_block_id(
        block.id,
    )
    .then(|| {
        let props = pumpkin_data::block_properties::CopperBulbLikeProperties::from_state_id(
            world.get_block_state(position).id,
        );
        ("lit".to_string(), props.r#lit.to_string())
    });
    let is_smokey = crate::block::blocks::campfire::CampfireBlock::is_smokey_pos(world, position);
    let biome = Some(world.get_biome(position).registry_id.to_string());

    player.trigger_advancement(
        crate::entity::player::advancement::trigger::AdvancementTrigger::ItemUsedOnBlock {
            block_id: format!("minecraft:{}", block.name),
            item_id: used_item.item.registry_key.to_string(),
            state,
            smokey: Some(is_smokey),
            biome,
        },
    );
}

fn sync_used_hand_item(
    player: &Player,
    hand: Hand,
    slot_index: usize,
    before: &ItemStack,
    after: ItemStack,
) {
    if after.are_equal(before) {
        return;
    }

    // Broadcast the break entity status before the slot sync; the client
    // needs the old item texture in the slot for break particles.
    if before.is_damageable() && after.is_empty() {
        let slot = if slot_index == player.inventory.get_selected_slot() as usize {
            &EquipmentSlot::MAIN_HAND
        } else {
            &EquipmentSlot::OFF_HAND
        };
        player.increment_stat(StatisticCategory::Broken, i32::from(before.item.id), 1);
        player.world().send_entity_status(
            player.get_entity(),
            equipment_break_status(slot),
            ActorEventID::None,
        );
    }

    player.inventory().set_stack_in_hand(hand, after.clone());
    player.sync_hand_slot(slot_index, after);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use arc_swap::ArcSwap;
    use pumpkin_config::{AdvancedConfiguration, BasicConfiguration, TelemetryConfig};
    use pumpkin_data::Block;
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;
    use pumpkin_data::packet::CURRENT_MC_VERSION;
    use pumpkin_protocol::ConnectionState;
    use pumpkin_protocol::codec::var_int::VarInt;
    use pumpkin_protocol::java::client::play::{CBlockUpdate, CSetPlayerInventory};
    use pumpkin_protocol::java::packet_decoder::TCPNetworkDecoder;
    use pumpkin_protocol::java::server::play::SUseItemOn;
    use pumpkin_protocol::packet::MultiVersionJavaPacket;
    use pumpkin_util::GameMode;
    use pumpkin_util::math::{position::BlockPos, vector2::Vector2, vector3::Vector3};
    use pumpkin_world::world::BlockFlags;
    use uuid::Uuid;

    use crate::data::VanillaData;
    use crate::entity::EntityBase;
    use crate::entity::player::Player;
    use crate::net::java::JavaClient;
    use crate::net::java::pending::PendingConnection;
    use crate::net::{ClientPlatform, GameProfile, PacketRateLimiter, PlayerConfig};
    use crate::server::Server;

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_and_unloaded_block_place_resync_blocks_and_hand_slot()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let basic = BasicConfiguration {
            default_level_name: directory.path().join("world").to_string_lossy().into_owned(),
            allow_nether: false,
            allow_end: false,
            ..Default::default()
        };
        let mut advanced = AdvancedConfiguration::default();
        advanced.networking.bedrock.online_mode = false;
        let server = Server::new(
            basic,
            advanced,
            TelemetryConfig::default(),
            VanillaData::default(),
            vec![],
        )
        .await?;
        let world = server.worlds.load().first().cloned().ok_or("No world")?;

        let (transport, peer) = tokio::io::duplex(1 << 16);
        let (read, write) = tokio::io::split(transport);
        let pending = PendingConnection::from_transport(
            Box::new(read),
            Box::new(write),
            "127.0.0.1:25565".parse()?,
            0,
            PacketRateLimiter::new(false, 0.0, 0.0),
            Arc::downgrade(&server),
        );
        let profile = GameProfile {
            id: Uuid::new_v4(),
            name: "PlaceTest".into(),
            properties: ArcSwap::from_pointee(vec![]),
            profile_actions: None,
        };
        let mut client = JavaClient::from_pending(pending, profile.clone(), PlayerConfig::default());
        client.connection_state.store(ConnectionState::Play);
        client.start_outgoing_packet_task();
        let player = Arc::new(Player::new(
            Arc::new(ClientPlatform::Java(client)),
            profile,
            PlayerConfig::default(),
            &world,
            GameMode::Survival,
        ));
        player.set_client_loaded(true);
        player.get_entity().set_pos(Vector3::new(8.5, 65.0, 8.5));
        world.add_player(&player)?;

        // Load chunk (0, 0), place floor at y=64, leave (8, 65, 8) blocked by the player's own hitbox.
        world.level.get_or_fetch_chunk(Vector2::new(0, 0), |_| ()).await;
        let clicked = BlockPos::new(8, 64, 8);
        world.set_block_state(&clicked, Block::STONE.default_state.id, BlockFlags::NOTIFY_ALL);

        let slot = player.inventory().get_selected_slot() as usize;
        player
            .inventory()
            .set_stack_in_hand(pumpkin_util::Hand::Right, ItemStack::new(8, &Item::COBBLESTONE));

        let (peer_read, _peer_write) = tokio::io::split(peer);
        let mut decoder = TCPNetworkDecoder::new(tokio::io::BufReader::new(peer_read));

        let java = player.client.java().ok_or("No Java client")?;
        let packet = SUseItemOn {
            hand: VarInt(0),
            position: clicked,
            face: VarInt(1), // Top -> target (8, 65, 8) occupied by player hitbox
            cursor_pos: Vector3::new(0.5, 1.0, 0.5),
            inside_block: false,
            is_against_world_border: false,
            sequence: VarInt(1),
        };
        java.handle_use_item_on(&player, &packet, &server)?;

        assert_eq!(player.inventory().held_item().item_count, 8);
        let mut block_updates = 0usize;
        let mut slot_syncs = 0usize;
        for _ in 0..8 {
            match tokio::time::timeout(Duration::from_millis(80), decoder.get_raw_packet()).await {
                Ok(Ok(pkt)) if pkt.id == CBlockUpdate::to_id(CURRENT_MC_VERSION) => {
                    block_updates += 1;
                }
                Ok(Ok(pkt)) if pkt.id == CSetPlayerInventory::to_id(CURRENT_MC_VERSION) => {
                    slot_syncs += 1;
                }
                Ok(Ok(_)) => continue,
                _ => break,
            }
        }
        assert!(block_updates >= 2, "expected clicked + adjacent CBlockUpdate, got {block_updates}");
        assert!(
            slot_syncs >= 1,
            "expected CSetPlayerInventory hand resync for slot {slot}"
        );

        // Now test unloaded chunk rejection: player stands near (200, 65, 8) in unloaded chunk
        let far_clicked = BlockPos::new(200, 64, 8);
        player.get_entity().set_pos(Vector3::new(200.5, 65.0, 8.5));
        let far_packet = SUseItemOn {
            hand: VarInt(0),
            position: far_clicked,
            face: VarInt(1),
            cursor_pos: Vector3::new(0.5, 1.0, 0.5),
            inside_block: false,
            is_against_world_border: false,
            sequence: VarInt(2),
        };
        java.handle_use_item_on(&player, &far_packet, &server)?;
        assert_eq!(player.inventory().held_item().item_count, 8);
        let mut far_block_updates = 0usize;
        let mut far_slot_syncs = 0usize;
        for _ in 0..8 {
            match tokio::time::timeout(Duration::from_millis(80), decoder.get_raw_packet()).await {
                Ok(Ok(pkt)) if pkt.id == CBlockUpdate::to_id(CURRENT_MC_VERSION) => {
                    far_block_updates += 1;
                }
                Ok(Ok(pkt)) if pkt.id == CSetPlayerInventory::to_id(CURRENT_MC_VERSION) => {
                    far_slot_syncs += 1;
                }
                Ok(Ok(_)) => continue,
                _ => break,
            }
        }
        assert!(far_block_updates >= 2, "expected unloaded-chunk CBlockUpdate resync");
        assert!(
            far_slot_syncs >= 1,
            "expected unloaded-chunk CSetPlayerInventory resync"
        );

        world.level.shutdown().await;
        Ok(())
    }
}
