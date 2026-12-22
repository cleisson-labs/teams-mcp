use serde_json::json;
use teams_mcp::{
    markdown::{ContentFormat, build_quote_reply, render_content},
    operations::{Operation, tools},
    write_ops::{
        build_draft_update_from_existing, build_one_on_one_thread_request, empty_drafts_response,
        empty_saved_response, extract_created_id, resolve_draft_thread_id,
    },
};

#[test]
fn markdown_renders_rich_html_mentions_safe_links_and_quote_replies() {
    let rendered = render_content(
        "Hello **bold** _italic_ ~~old~~ `code` snake_case_var\n\n- item 1\n- [safe](https://example.test/a?x=1&y=2)\n- [xss](javascript:alert(1))\n\nPing @[Jane Doe](8:orgid:11111111-1111-1111-1111-111111111111) <script>bad()</script>",
        ContentFormat::Markdown,
    );
    assert_eq!(rendered.message_type, "RichText/Html");
    assert!(
        rendered.content.contains("<strong>bold</strong>"),
        "{}",
        rendered.content
    );
    assert!(
        rendered.content.contains("<em>italic</em>"),
        "{}",
        rendered.content
    );
    assert!(
        rendered.content.contains("<s>old</s>"),
        "{}",
        rendered.content
    );
    assert!(
        rendered.content.contains("<code>code</code>"),
        "{}",
        rendered.content
    );
    assert!(
        rendered.content.contains("snake_case_var"),
        "{}",
        rendered.content
    );
    assert!(
        !rendered.content.contains("<em>case</em>"),
        "{}",
        rendered.content
    );
    assert!(
        rendered.content.contains("<ul><li>item 1</li>"),
        "{}",
        rendered.content
    );
    assert!(
        rendered
            .content
            .contains("<a href=\"https://example.test/a?x=1&amp;y=2\">safe</a>"),
        "{}",
        rendered.content
    );
    assert!(
        !rendered.content.contains("href=\"javascript:"),
        "{}",
        rendered.content
    );
    assert!(
        rendered
            .content
            .contains("&lt;script&gt;bad()&lt;/script&gt;"),
        "{}",
        rendered.content
    );
    assert!(
        rendered.content.contains("<at id=\"0\">Jane Doe</at>"),
        "{}",
        rendered.content
    );
    assert_eq!(rendered.mentions.len(), 1);
    assert_eq!(
        rendered.mentions[0]["mentioned"]["id"],
        "8:orgid:11111111-1111-1111-1111-111111111111"
    );

    let plain = render_content("**not bold**", ContentFormat::Text);
    assert_eq!(plain.message_type, "Text");
    assert_eq!(plain.content, "**not bold**");

    let target = json!({
        "id": "1700000000001",
        "from": "https://amer.ng.msg.teams.microsoft.com/v1/users/ME/contacts/8:orgid:22222222-2222-2222-2222-222222222222",
        "imdisplayname": "Alice",
        "messagetype": "Text",
        "content": "Original question?"
    });
    let quoted = build_quote_reply(&target, &plain);
    assert_eq!(quoted.message_type, "RichText/Html");
    assert!(quoted.content.contains("http://schema.skype.com/Reply"));
    assert!(quoted.content.contains("itemid=\"1700000000001\""));
    assert!(quoted.content.contains("Original question?"));
    assert!(
        quoted
            .qtd_msgs
            .as_deref()
            .unwrap()
            .contains("1700000000001")
    );
}

#[test]
fn write_tools_validate_arguments_build_requests_and_normalize_responses() {
    let profile = json!({
        "id": "11111111-1111-1111-1111-111111111111",
        "mri": "8:orgid:11111111-1111-1111-1111-111111111111",
        "tenantId": "99999999-9999-9999-9999-999999999999",
        "displayName": "Test User"
    });

    // Send message with threadRootId + subject + importance
    let send = Operation::parse(
        "teams_send_message",
        json!({
            "conversationId": "19:chan@thread.tacv2",
            "threadRootId": "1700000000001",
            "content": "Hello **team**",
            "subject": "Update",
            "importance": "high"
        }),
    )
    .unwrap();
    let req = &send.requests_with_profile(&profile)[0];
    assert_eq!(req.service, "chat");
    assert_eq!(req.method, "POST");
    assert!(
        req.path
            .contains("19%3Achan%40thread.tacv2%3Bmessageid%3D1700000000001/messages")
    );
    let body = req.body.as_ref().unwrap();
    assert_eq!(body["messagetype"], "RichText/Html");
    assert!(
        body["content"]
            .as_str()
            .unwrap()
            .contains("<strong>team</strong>")
    );
    assert_eq!(body["properties"]["subject"], "Update");
    assert_eq!(body["properties"]["importance"], "high");

    let sent_out = send
        .finish(
            vec![json!({
                "OriginalArrivalTime": 1700000000999u64,
                "_location": "https://amer.ng.msg.teams.microsoft.com/v1/users/ME/conversations/19:chan@thread.tacv2/messages/1700000000999"
            })],
            &profile,
        )
        .unwrap();
    assert_eq!(sent_out["messageId"], "1700000000999");
    assert_eq!(sent_out["conversationId"], "19:chan@thread.tacv2");
    assert_eq!(sent_out["threadRootId"], "1700000000001");
    assert!(
        sent_out["webUrl"]
            .as_str()
            .unwrap()
            .contains("parentMessageId=1700000000001")
    );

    // 1:1 thread auto-create helper
    let thread_req = build_one_on_one_thread_request(
        "19:11111111-1111-1111-1111-111111111111_22222222-2222-2222-2222-222222222222@unq.gbl.spaces",
    )
    .expect("1:1 thread request");
    assert_eq!(thread_req.method, "POST");
    assert_eq!(thread_req.path, "/v1/threads");
    assert_eq!(
        thread_req.body.as_ref().unwrap()["properties"]["uniquerosterthread"],
        "true"
    );
    assert!(build_one_on_one_thread_request("48:notes").is_none());

    // Update message
    let update = Operation::parse(
        "teams_update_message",
        json!({"conversationId": "48:notes", "messageId": "1700000000999", "content": "Edited"}),
    )
    .unwrap();
    let req = &update.requests_with_profile(&profile)[0];
    assert_eq!(req.method, "PUT");
    assert_eq!(
        req.path,
        "/v1/users/ME/conversations/48%3Anotes/messages/1700000000999"
    );

    // Delete message
    let del = Operation::parse(
        "teams_delete_message",
        json!({"conversationId": "48:notes", "messageId": "1700000000999"}),
    )
    .unwrap();
    let req = &del.requests_with_profile(&profile)[0];
    assert_eq!(req.method, "DELETE");
    assert_eq!(req.query, vec![("behavior".into(), "softDelete".into())]);

    // Reactions
    let add_rx = Operation::parse(
        "teams_add_reaction",
        json!({"conversationId": "48:notes", "messageId": "1700000000999", "reaction": "like"}),
    )
    .unwrap();
    let req = &add_rx.requests_with_profile(&profile)[0];
    assert_eq!(req.method, "PUT");
    assert_eq!(req.query, vec![("name".into(), "emotions".into())]);
    assert_eq!(req.body.as_ref().unwrap()["emotions"]["key"], "like");

    let rem_rx = Operation::parse(
        "teams_remove_reaction",
        json!({"conversationId": "48:notes", "messageId": "1700000000999", "reaction": "like"}),
    )
    .unwrap();
    let req = &rem_rx.requests_with_profile(&profile)[0];
    assert_eq!(req.method, "DELETE");
    assert_eq!(req.query, vec![("name".into(), "emotions".into())]);

    // Mark read
    let mark = Operation::parse(
        "teams_mark_read",
        json!({"conversationId": "48:notes", "messageId": "1700000000999"}),
    )
    .unwrap();
    let req = &mark.requests_with_profile(&profile)[0];
    assert_eq!(req.method, "PUT");
    assert_eq!(
        req.query,
        vec![("name".into(), "consumptionhorizon".into())]
    );
    assert_eq!(
        req.body.as_ref().unwrap()["consumptionhorizon"],
        "1700000000999;1700000000999;1700000000999"
    );
    assert!(
        Operation::parse(
            "teams_mark_read",
            json!({"conversationId": "48:notes", "messageId": "not-numeric"})
        )
        .is_err()
    );

    // Save / Unsave / List saved
    let save = Operation::parse(
        "teams_save_message",
        json!({
            "conversationId": "19:chan@thread.tacv2",
            "threadRootId": "1700000000001",
            "messageId": "1700000000999"
        }),
    )
    .unwrap();
    let req = &save.requests_with_profile(&profile)[0];
    assert_eq!(req.method, "PUT");
    assert_eq!(
        req.path,
        "/v1/users/ME/conversations/19%3Achan%40thread.tacv2/rcmetadata/1700000000001"
    );
    assert_eq!(req.body.as_ref().unwrap()["s"], 1);
    assert_eq!(req.body.as_ref().unwrap()["mid"], 1700000000999u64);

    let unsave = Operation::parse(
        "teams_unsave_message",
        json!({"conversationId": "48:notes", "messageId": "1700000000999"}),
    )
    .unwrap();
    assert_eq!(
        unsave.requests_with_profile(&profile)[0]
            .body
            .as_ref()
            .unwrap()["s"],
        0
    );

    let empty_saved = empty_saved_response();
    assert_eq!(empty_saved["returned"], 0);

    // Group chat requires 2+ other members
    assert!(
        Operation::parse(
            "teams_create_group_chat",
            json!({"members": ["22222222-2222-2222-2222-222222222222"]})
        )
        .is_err()
    );
    let grp = Operation::parse(
        "teams_create_group_chat",
        json!({
            "members": [
                "8:orgid:22222222-2222-2222-2222-222222222222",
                "33333333-3333-3333-3333-333333333333"
            ],
            "topic": "Release Sync"
        }),
    )
    .unwrap();
    let req = &grp.requests_with_profile(&profile)[0];
    assert_eq!(req.path, "/v1/threads");
    assert_eq!(
        req.body.as_ref().unwrap()["members"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        req.body.as_ref().unwrap()["properties"]["topic"],
        "Release Sync"
    );
    let grp_out = grp
        .finish(
            vec![json!({"_location": "https://amer.ng.msg.teams.microsoft.com/v1/threads/19:newgroup@thread.v2"})],
            &profile,
        )
        .unwrap();
    assert_eq!(grp_out["conversationId"], "19:newgroup@thread.v2");

    // Presence
    let pres = Operation::parse("teams_get_presence", json!({})).unwrap();
    let req = &pres.requests_with_profile(&profile)[0];
    assert_eq!(req.service, "presence");
    assert_eq!(req.path, "/v1/me/presence");
    let pres_out = pres
        .finish(
            vec![json!({"availability": "Busy", "activity": "InACall"})],
            &profile,
        )
        .unwrap();
    assert_eq!(pres_out["availability"], "Busy");
    assert_eq!(pres_out["activity"], "InACall");

    assert_eq!(
        extract_created_id(&json!({"_location": "https://x.test/v1/users/ME/drafts/12345"})),
        Some("12345".into())
    );
}

#[test]
fn draft_tools_map_notes_thread_handle_regular_and_scheduled_and_filter_tombstones() {
    let oid = "11111111-1111-1111-1111-111111111111";
    let profile = json!({
        "id": oid,
        "mri": format!("8:orgid:{oid}"),
        "tenantId": "99999999-9999-9999-9999-999999999999",
        "displayName": "Test User"
    });
    let notes_thread = format!("19:teamsstream_notes_{oid}@thread.v2");
    assert_eq!(resolve_draft_thread_id("48:notes", None, oid), notes_thread);
    assert_eq!(
        resolve_draft_thread_id("19:chan@thread.tacv2", Some("100"), oid),
        "19:chan@thread.tacv2;messageid=100"
    );

    // Regular draft on 48:notes
    let create_reg = Operation::parse(
        "teams_create_draft",
        json!({"conversationId": "48:notes", "content": "Draft **text**"}),
    )
    .unwrap();
    let req = &create_reg.requests_with_profile(&profile)[0];
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, "/v1/users/ME/drafts");
    let body = req.body.as_ref().unwrap();
    assert_eq!(body["draftType"], "RegularDraft");
    assert_eq!(body["innerThreadId"], notes_thread);
    assert_eq!(body["message"]["conversationid"], "48:drafts");

    // Scheduled draft
    let create_sch = Operation::parse(
        "teams_create_draft",
        json!({
            "conversationId": "48:notes",
            "content": "Later",
            "scheduleAt": "2030-01-15T14:30:00Z"
        }),
    )
    .unwrap();
    let body = create_sch.requests_with_profile(&profile)[0]
        .body
        .clone()
        .unwrap();
    assert_eq!(body["draftType"], "ScheduledDraft");
    assert_eq!(body["message"]["conversationid"], notes_thread);
    assert!(
        body["draftDetails"]["sendAt"]
            .as_str()
            .unwrap()
            .chars()
            .all(|c| c.is_ascii_digit())
    );

    // List drafts filters tombstones (`properties.deletetime`) and normalizes 48:notes back
    let list = Operation::parse("teams_list_drafts", json!({})).unwrap();
    let listed = list
        .finish(
            vec![json!({
                "drafts": [
                    {
                        "id": "1700000001000",
                        "draftType": "RegularDraft",
                        "innerThreadId": notes_thread,
                        "messagetype": "RichText/Html",
                        "content": "<p>Active draft</p>",
                        "composetime": "2026-12-21T10:00:00Z",
                        "properties": {}
                    },
                    {
                        "id": "1700000001001",
                        "draftType": "RegularDraft",
                        "innerThreadId": notes_thread,
                        "messagetype": "RichText/Html",
                        "content": "",
                        "properties": { "deletetime": "1700000001500" }
                    },
                    {
                        "id": "1700000001002",
                        "draftType": "ScheduledDraft",
                        "innerThreadId": "19:chan@thread.tacv2;messageid=555",
                        "messagetype": "Text",
                        "content": "Scheduled reply",
                        "draftDetails": { "sendAt": "1894717800000" },
                        "properties": {}
                    }
                ]
            })],
            &profile,
        )
        .unwrap();
    let drafts = listed["drafts"].as_array().unwrap();
    assert_eq!(drafts.len(), 2);
    assert_eq!(drafts[0]["draftId"], "1700000001000");
    assert_eq!(drafts[0]["conversationId"], "48:notes");
    assert_eq!(drafts[0]["content"], "Active draft");
    assert_eq!(drafts[1]["conversationId"], "19:chan@thread.tacv2");
    assert_eq!(drafts[1]["threadRootId"], "555");
    assert_eq!(drafts[1]["draftType"], "ScheduledDraft");
    assert!(drafts[1]["scheduledAt"].as_str().is_some());

    // Update draft preserving existing target + schedule when omitted
    let existing_raw = json!({
        "id": "1700000001002",
        "draftType": "ScheduledDraft",
        "innerThreadId": "19:chan@thread.tacv2;messageid=555",
        "draftDetails": { "sendAt": "1894717800000" }
    });
    let update_req = build_draft_update_from_existing(
        "1700000001002",
        "Updated text",
        None,
        None,
        ContentFormat::Auto,
        None,
        None,
        Some(&existing_raw),
        &profile,
    )
    .unwrap();
    assert_eq!(update_req.method, "PUT");
    assert_eq!(update_req.path, "/v1/users/ME/drafts/1700000001002");
    let ubody = update_req.body.unwrap();
    assert_eq!(ubody["draftType"], "ScheduledDraft");
    assert_eq!(ubody["innerThreadId"], "19:chan@thread.tacv2;messageid=555");
    assert_eq!(ubody["draftDetails"]["sendAt"], "1894717800000");
    assert_eq!(ubody["message"]["id"], "1700000001002");
    assert_eq!(ubody["message"]["properties"]["draftId"], "1700000001002");

    // Delete draft has NO softDelete query
    let del_draft =
        Operation::parse("teams_delete_draft", json!({"draftId": "1700000001002"})).unwrap();
    let req = &del_draft.requests_with_profile(&profile)[0];
    assert_eq!(req.method, "DELETE");
    assert_eq!(req.path, "/v1/users/ME/drafts/1700000001002");
    assert!(req.query.is_empty());

    assert_eq!(empty_drafts_response()["count"], 0);
}

#[test]
fn draft_create_omits_client_draft_id_while_update_sets_server_draft_id() {
    let oid = "11111111-1111-1111-1111-111111111111";
    let profile = json!({
        "id": oid,
        "mri": format!("8:orgid:{oid}"),
        "tenantId": "99999999-9999-9999-9999-999999999999",
        "displayName": "Test User"
    });

    // POST (create) must omit properties.draftId so Teams Web assigns the server ID on sync.
    let create_reg = Operation::parse(
        "teams_create_draft",
        json!({"conversationId": "19:group@thread.v2", "content": "Hello"}),
    )
    .unwrap();
    let reg_body = create_reg.requests_with_profile(&profile)[0]
        .body
        .clone()
        .unwrap();
    assert!(
        reg_body["message"]["properties"].get("draftId").is_none(),
        "POST RegularDraft must not set properties.draftId to a clientmessageid: {}",
        reg_body["message"]["properties"]
    );

    let create_sch = Operation::parse(
        "teams_create_draft",
        json!({
            "conversationId": "19:group@thread.v2",
            "content": "Scheduled hello",
            "scheduleAt": "2030-01-15T14:30:00Z"
        }),
    )
    .unwrap();
    let sch_body = create_sch.requests_with_profile(&profile)[0]
        .body
        .clone()
        .unwrap();
    assert!(
        sch_body["message"]["properties"].get("draftId").is_none(),
        "POST ScheduledDraft must not set properties.draftId to a clientmessageid: {}",
        sch_body["message"]["properties"]
    );

    // PUT (update) must still include the real server draftId in properties.draftId.
    let update_reg = build_draft_update_from_existing(
        "1797953142141",
        "Updated",
        Some("19:group@thread.v2"),
        None,
        ContentFormat::Html,
        None,
        None,
        None,
        &profile,
    )
    .unwrap();
    assert_eq!(
        update_reg.body.unwrap()["message"]["properties"]["draftId"],
        "1797953142141"
    );
}

#[test]
fn draft_list_prefers_edittime_or_newer_version_for_updated_at() {
    let oid = "11111111-1111-1111-1111-111111111111";
    let profile = json!({
        "id": oid,
        "mri": format!("8:orgid:{oid}"),
        "tenantId": "99999999-9999-9999-9999-999999999999",
        "displayName": "Test User"
    });

    // normalize_drafts must reflect edits from properties.edittime (string/number) or newer version.
    let list = Operation::parse("teams_list_drafts", json!({})).unwrap();
    let listed = list
        .finish(
            vec![json!({
                "drafts": [
                    {
                        "id": "1797953142141",
                        "draftType": "RegularDraft",
                        "innerThreadId": "19:group@thread.v2",
                        "messagetype": "RichText/Html",
                        "content": "<p>Edited with string edittime</p>",
                        "originalarrivaltime": "2026-12-22T15:25:42.1410000Z",
                        "version": "1797953485320",
                        "properties": { "edittime": "1797953485020" }
                    },
                    {
                        "id": "1797953142142",
                        "draftType": "RegularDraft",
                        "innerThreadId": "19:group@thread.v2",
                        "messagetype": "RichText/Html",
                        "content": "<p>Edited with numeric edittime</p>",
                        "originalarrivaltime": "2026-12-22T15:25:42.1410000Z",
                        "properties": { "edittime": 1797953485020u64 }
                    },
                    {
                        "id": "1797953142143",
                        "draftType": "RegularDraft",
                        "innerThreadId": "19:group@thread.v2",
                        "messagetype": "RichText/Html",
                        "content": "<p>Edited with version only</p>",
                        "originalarrivaltime": "2026-12-22T15:25:42.1410000Z",
                        "version": "1797953485020",
                        "properties": {}
                    },
                    {
                        "id": "1797953142144",
                        "draftType": "RegularDraft",
                        "innerThreadId": "19:group@thread.v2",
                        "messagetype": "Text",
                        "content": "Unedited with zero version",
                        "originalarrivaltime": "2026-12-22T15:25:42.1410000Z",
                        "version": "0",
                        "properties": { "edittime": "0" }
                    },
                    {
                        "id": "1797953142145",
                        "draftType": "RegularDraft",
                        "innerThreadId": "19:group@thread.v2",
                        "messagetype": "Text",
                        "content": "Version-only timestamp",
                        "version": 1797953485020u64,
                        "properties": {}
                    }
                ]
            })],
            &profile,
        )
        .unwrap();
    let drafts = listed["drafts"].as_array().unwrap();
    assert_eq!(drafts.len(), 5);
    assert_eq!(drafts[0]["updatedAt"], "2026-12-22T15:31:25.02Z");
    assert_eq!(drafts[1]["updatedAt"], "2026-12-22T15:31:25.02Z");
    assert_eq!(drafts[2]["updatedAt"], "2026-12-22T15:31:25.02Z");
    assert_eq!(drafts[3]["updatedAt"], "2026-12-22T15:25:42.1410000Z");
    assert_eq!(drafts[4]["updatedAt"], "2026-12-22T15:31:25.02Z");
}

#[test]
fn indexed_shared_files_builds_substrate_allfiles_request() {
    let profile = json!({
        "id": "11111111-1111-1111-1111-111111111111",
        "tenantId": "22222222-2222-2222-2222-222222222222"
    });
    let op = Operation::parse(
        "teams_get_shared_files",
        json!({"conversationId": "19:chat@thread.v2", "indexed": true, "limit": 25}),
    )
    .unwrap();
    let req = &op.requests_with_profile(&profile)[0];
    assert_eq!(req.service, "substrate");
    assert_eq!(req.method, "GET");
    assert_eq!(
        req.path,
        "/AllFiles/api/users('OID%3A11111111-1111-1111-1111-111111111111%4022222222-2222-2222-2222-222222222222')/AllShared"
    );
    assert!(
        req.query
            .contains(&("ThreadId".into(), "19:chat@thread.v2".into()))
    );
    assert!(req.query.contains(&("PageSize".into(), "25".into())));
}

#[test]
fn tool_catalog_has_accurate_annotations_for_read_and_write_tools() {
    let list = tools();
    let by_name =
        |name: &str| serde_json::to_value(list.iter().find(|t| t.name == name).unwrap()).unwrap();
    assert_eq!(
        by_name("teams_get_file")["annotations"]["readOnlyHint"],
        true
    );
    assert_eq!(
        by_name("teams_list_drafts")["annotations"]["readOnlyHint"],
        true
    );
    assert_eq!(
        by_name("teams_list_saved")["annotations"]["readOnlyHint"],
        true
    );
    assert_eq!(
        by_name("teams_get_presence")["annotations"]["readOnlyHint"],
        true
    );

    assert_eq!(
        by_name("teams_send_message")["annotations"]["readOnlyHint"],
        false
    );
    assert_eq!(
        by_name("teams_send_message")["annotations"]["destructiveHint"],
        false
    );
    assert_eq!(
        by_name("teams_send_message")["annotations"]["idempotentHint"],
        false
    );

    assert_eq!(
        by_name("teams_add_reaction")["annotations"]["readOnlyHint"],
        false
    );
    assert_eq!(
        by_name("teams_add_reaction")["annotations"]["destructiveHint"],
        false
    );
    assert_eq!(
        by_name("teams_add_reaction")["annotations"]["idempotentHint"],
        true
    );

    assert_eq!(
        by_name("teams_delete_message")["annotations"]["destructiveHint"],
        true
    );
    assert_eq!(
        by_name("teams_delete_draft")["annotations"]["destructiveHint"],
        true
    );
    assert_eq!(
        by_name("teams_update_draft")["annotations"]["destructiveHint"],
        true
    );
}
