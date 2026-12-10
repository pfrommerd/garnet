use jj_lib::{
    backend::{Signature, Timestamp},
    commit::Commit,
    store::Store,
};
use ssh_key::{HashAlg, LineEnding, PrivateKey, private::Ed25519Keypair};
use std::sync::Arc;

use super::*;

async fn sign(store: &Arc<Store>, commit: &Commit, key: &PrivateKey) -> Commit {
    store
        .write_commit(
            commit.store_commit().as_ref().clone(),
            Some(&mut |bytes| {
                Ok(key
                    .sign("git", HashAlg::Sha256, bytes)
                    .unwrap()
                    .to_pem(LineEnding::LF)
                    .unwrap()
                    .into_bytes())
            }),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn shows_coauthors_and_verified_signers_with_the_selected_roster() {
    let dir = tempfile::tempdir().unwrap();
    let settings =
        UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None).unwrap();
    let (workspace, repo) = Workspace::init_simple(&settings, dir.path(), WorkspaceName::DEFAULT)
        .await
        .unwrap();
    let root = repo.store().root_commit();
    let ada_key = PrivateKey::from(Ed25519Keypair::from_seed(&[13; 32]));
    let bot_key = PrivateKey::from(Ed25519Keypair::from_seed(&[17; 32]));
    let now = Timestamp::now();
    let mut timestamp = now;
    timestamp.timestamp.0 -= 8 * 86400 * 1000;
    let ada = Signature {
        name: "Recorded Ada".into(),
        email: "ada@example.org".into(),
        timestamp,
    };
    let mut nearby_ada = ada.clone();
    nearby_ada.timestamp.timestamp.0 += 10 * 60 * 1000;
    let mut recent_ada = ada.clone();
    recent_ada.timestamp = now;
    recent_ada.timestamp.timestamp.0 -= 2 * 3600 * 1000;
    let bot = Signature {
        name: "Recorded Committer".into(),
        email: "other@example.org".into(),
        timestamp: recent_ada.timestamp,
    };

    let mut tx = repo.start_transaction();
    let alone = tx
        .repo_mut()
        .new_commit(vec![root.id().clone()], root.tree())
        .set_author(ada.clone())
        .set_committer(nearby_ada)
        .set_description("One author")
        .write()
        .await
        .unwrap();
    let alone = sign(repo.store(), &alone, &ada_key).await;
    let pair = tx
        .repo_mut()
        .new_commit(vec![alone.id().clone()], root.tree())
        .set_author(ada.clone())
        .set_committer(recent_ada)
        .set_description("Two authors\n\nCo-authored-by: Recorded Bob <bob@example.org>\n")
        .write()
        .await
        .unwrap();
    let pair = sign(repo.store(), &pair, &ada_key).await;
    let mut tree = MergedTreeBuilder::new(root.tree());
    for (username, public_key) in [
        ("ada", Some(&ada_key)),
        ("bob", None),
        ("bot", Some(&bot_key)),
    ] {
        let path =
            RepoPathBuf::from_internal_string(format!(".agents/{username}/info.kdl")).unwrap();
        let mut info = format!("name \"Profile {username}\"\nemail \"{username}@example.org\"\n");
        if let Some(key) = public_key {
            info.push_str(&format!(
                "signing-key \"{}\"\n",
                key.public_key().to_openssh().unwrap()
            ));
        }
        let id = repo
            .store()
            .write_file(&path, &mut info.as_bytes())
            .await
            .unwrap();
        tree.set_or_remove(
            path,
            Some(TreeValue::File {
                id,
                executable: false,
                copy_id: CopyId::placeholder(),
            }),
        );
    }
    let tip = tx.repo_mut().new_commit(vec![pair.id().clone()], tree.write_tree().await.unwrap())
        .set_author(ada).set_committer(bot)
        .set_description("Three authors\n\nCo-authored-by: Recorded Bob <bob@example.org>\nCo-authored-by: Carol <carol@example.org>\n")
        .write().await.unwrap();
    let tip = sign(repo.store(), &tip, &bot_key).await;
    let id = tip.id().hex();
    let app = crate::router(
        HOST.into(),
        crate::Sources::Single(
            workspace.repo_loader().clone(),
            crate::repository::WorkspaceId::test("test"),
        ),
    );

    let history = request(&app, &format!("/history/{id}"), StatusCode::OK).await;
    let line = |title: &str| {
        history
            .split_once(&format!(">{title}</a>"))
            .unwrap()
            .1
            .split_once("<div class=\"commit-attribution\">")
            .unwrap()
            .1
            .split_once("</div>")
            .unwrap()
            .0
    };
    let single = line("One author");
    let author_date = crate::repository::date(timestamp, "%Y-%m-%dT%H:%M:%S%:z");
    assert!(single.contains(&format!(">ada</span></span> <time datetime=\"{author_date}\"")));
    assert!(single.ends_with(">last week</time>") && !single.contains("committed by"));
    let two = line("Two authors");
    assert!(two.contains(">ada,</span></span> ") && two.contains(">bob</span></span> <span><time"));
    assert!(two.contains(">last week</time>,</span> <span>committed by</span> "));
    assert!(two.contains(">ada</span></span> <time") && two.ends_with(">2 hours ago</time>"));
    let three = line("Three authors");
    assert!(three.contains(">ada,</span></span> <span>others</span> <span><time"));
    assert!(three.contains(">last week</time>,</span> <span>committed by</span> "));
    assert!(three.contains(">bot</span></span> <time") && three.ends_with(">2 hours ago</time>"));
    assert!(
        !three.contains("Recorded Committer")
            && !three.contains(">bob")
            && !three.contains("authored")
            && !three.contains("Carol")
    );
    assert!(three.contains(&format!("/agent/{id}/bot/icon")));

    let browse = request(&app, &format!("/tree/{id}"), StatusCode::OK).await;
    let summary = browse
        .split_once("<div class=\"panel-heading commit-summary\">")
        .unwrap()
        .1;
    let summary = summary.split_once("</table>").unwrap().0;
    let (people, rest) = summary.split_once("</div>").unwrap();
    assert!(people.starts_with("<div class=\"commit-attribution commit-people\""));
    assert_eq!(people.matches("<img").count(), 3);
    assert!(
        people.contains(&format!("/agent/{id}/ada/icon"))
            && people.contains("/agent/placeholder.png")
    );
    assert!(
        people.contains(">ada</span> <span>and others</span>") && !people.contains("committed")
    );
    let time = rest.find(">2 hours ago</time>").unwrap();
    assert!(
        rest.find("revision-identity").unwrap() < time
            && time < rest.find("directory-history").unwrap()
    );

    // Without a registered signing key the committer is unknown, whoever is recorded.
    for (commit, label, avatars) in [
        (
            &alone,
            ">Recorded Ada</span> <span>and</span> <span class=\"commit-person\">unknown</span></div>",
            2,
        ),
        (
            &pair,
            ">Recorded Ada</span> <span>and others</span></div>",
            3,
        ),
    ] {
        let page = request(
            &app,
            &format!("/tree/{}", commit.id().hex()),
            StatusCode::OK,
        )
        .await;
        let people = page
            .split_once("commit-people")
            .unwrap()
            .1
            .split_once("</table>")
            .unwrap()
            .0;
        assert!(people.contains(label), "{people}");
        assert_eq!(
            people
                .split_once("</div>")
                .unwrap()
                .0
                .matches("<img")
                .count(),
            avatars
        );
    }
    assert!(!history.contains("Unverified") && !browse.contains(">@ada"));

    let old = request(
        &app,
        &format!("/history/{}", pair.id().hex()),
        StatusCode::OK,
    )
    .await;
    assert!(
        old.contains("/agent/placeholder.png")
            && old.contains(">Recorded Ada,</span>")
            && old.contains("<span>committed by</span> ")
            && old.contains(">unknown</span>")
            && !old.contains("<span>committed</span>")
            && old.contains(">Recorded Bob</span>")
    );
    // The commit page lists every author and the committer on separate rows.
    let rows = |page: &str| {
        let credits = page.split_once("<div class=\"commit-credits\">").unwrap().1;
        let (authors, rest) = credits.split_once("</div>").unwrap();
        (
            authors.to_owned(),
            rest.split_once("</div>").unwrap().0.to_owned(),
        )
    };
    let (authors, committer) = rows(&request(&app, &format!("/commit/{id}"), StatusCode::OK).await);
    assert!(authors.contains(">Authored by</span>"));
    assert!(
        authors.contains(">ada,</span>")
            && authors.contains(">bob,</span>")
            && authors.contains(">Carol</span>")
    );
    assert!(committer.contains(">Committed by</span>") && committer.contains(">bot</span>"));
    // An older commit is attributed with the roster of the revision being browsed.
    let older = format!("/commit/{}", alone.id().hex());
    let (authors, committer) =
        rows(&request(&app, &format!("{older}?viewed={id}"), StatusCode::OK).await);
    assert!(authors.contains(">Authored by</span>") && authors.contains(">ada</span>"));
    assert!(
        committer.contains(">ada</span>") && committer.contains(&format!("/agent/{id}/ada/icon"))
    );
    let (authors, committer) = rows(&request(&app, &older, StatusCode::OK).await);
    assert!(authors.contains(">Recorded Ada</span>") && committer.contains(">unknown</span>"));

    let placeholder = app
        .handle(
            Request::builder()
                .uri("/agent/placeholder.png")
                .header("host", HOST)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(placeholder.status(), StatusCode::OK);
    assert_eq!(placeholder.headers()["content-type"], "image/png");
}
