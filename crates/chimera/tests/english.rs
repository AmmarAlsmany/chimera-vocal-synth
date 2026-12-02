//! Port of tests/english.test.ts.
use chimera::phonetics::Intonation;
use chimera::phonetics::english::{EnglishG2P, letter_to_sound};
use chimera::phonetics::Segment;
use std::io::Read;
use std::sync::OnceLock;

fn g2p() -> &'static EnglishG2P {
    static G: OnceLock<EnglishG2P> = OnceLock::new();
    G.get_or_init(|| {
        let path = format!("{}/../../public/data/cmudict.txt.gz", env!("CARGO_MANIFEST_DIR"));
        let gz = std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let mut text = String::new();
        flate2::read::GzDecoder::new(&gz[..]).read_to_string(&mut text).unwrap();
        let mut g = EnglishG2P::new();
        g.load_dict(&text);
        assert!(g.is_loaded());
        g
    })
}
fn ipa(s: &[Segment]) -> String {
    s.iter().map(|x| x.ipa.as_str()).collect()
}

#[test]
fn dictionary_words_with_stress_and_allophones() {
    let p = &g2p().to_phrases("Hello world")[0];
    assert_eq!(ipa(&p.segments), "həloʊwɝɫd");
    assert_eq!(p.segments.iter().find(|s| s.ipa == "oʊ").unwrap().stress, Some(1));
    let w = &g2p().to_phrases("water")[0];
    assert_eq!(ipa(&w.segments), "wɔɾɚ");
}

#[test]
fn punctuation_makes_phrases_and_question_intonation() {
    let ph = g2p().to_phrases("Is it on? Yes, it is.");
    assert_eq!(ph.len(), 3);
    assert_eq!(ph[0].intonation, Intonation::Question);
    assert_eq!(ph[2].intonation, Intonation::Statement);
}

#[test]
fn numbers_are_spelled_out_and_unknown_words_fall_back_to_rules() {
    let p = &g2p().to_phrases("42")[0];
    assert_eq!(p.words, ["forty", "two"]);
    assert!(ipa(&letter_to_sound("zorblat")).chars().count() > 4);
}

#[test]
fn a_phrase_lists_the_words_said_one_per_word_end() {
    // "--" and a lone apostrophe have no sound: they are not words of the phrase
    for text in ["hello -- world", "rock ' roll", "it's - fine"] {
        for p in g2p().to_phrases(text) {
            let ends = p.segments.iter().filter(|s| s.word_end == Some(true)).count();
            assert_eq!(p.words.len(), ends, "{text:?}: {:?}", p.words);
        }
    }
    assert_eq!(g2p().to_phrases("hello -- world")[0].words, ["hello", "world"]);
}

#[test]
fn words_that_are_also_object_property_names_do_not_break_the_front_end() {
    for w in ["constructor", "toString", "valueOf", "hasOwnProperty", "__proto__", "prototype"] {
        let p = &g2p().to_phrases(&format!("The {w} is ready."))[0];
        assert!(p.segments.len() > 5, "{w}");
    }
    assert!(!EnglishG2P::new().is_loaded());
    assert!(EnglishG2P::new().to_phrases("constructor")[0].segments.len() > 3); // no dictionary
}

#[test]
fn speech_aspiration_follows_english_word_and_syllable_onsets() {
    use chimera::control::score::ControlKey;
    use chimera::phonetics::planner::{PlanOptions, plan_utterance};

    for (text, expected) in [
        ("apply", &[0.36][..]),
        ("betray", &[0.36][..]),
        ("play", &[0.36][..]),
        ("up-to-go", &[0.22, 0.36][..]),
        ("up to go", &[0.22, 0.36][..]),
        ("actor", &[0.22, 0.22][..]),
        ("doctor", &[0.22, 0.22][..]),
        ("after", &[0.22][..]),
        ("happy", &[0.22][..]),
        ("upon", &[0.36][..]),
        ("attack", &[0.36, 0.22][..]),
    ] {
        let phrases = g2p().to_phrases(text);
        let p = &phrases[0];
        assert_eq!(p.segments.iter().filter(|s| s.word_end == Some(true)).count(), text.split_whitespace().count(), "{text}");
        let plan = plan_utterance(&p.segments, &PlanOptions { english_speech: true, ..Default::default() });
        let aspiration: Vec<_> = plan.gestures.iter().filter(|g| g.label_str() == "aspiration")
            .map(|g| g.targets.get(ControlKey::ABDUCTION).unwrap())
            .collect();
        assert_eq!(aspiration, expected, "{text}");
    }

    for text in ["city", "better"] {
        assert!(g2p().to_phrases(text)[0].segments.iter().any(|s| s.ipa == "ɾ"), "{text}");
    }
}

#[test]
fn possessive_dictionary_stems_do_not_fall_back_to_rules() {
    let g = g2p();
    // Possessives missing from CMUdict previously fell through to letter_to_sound
    // ("silicon's" → saɪlaɪkɑns, "memory's" → mɛmɔɹaɪs, "womens'" → woʊmɛns).
    assert_eq!(ipa(&g.word("silicon's", false)), "sɪləkənz");
    assert_eq!(ipa(&g.word("memory's", false)), "mɛmɚiz");

    // All three 's / s' voicing allomorphs (/ɪz/, /s/, /z/)
    assert_eq!(ipa(&g.word("quartz's", false)), "kwɔɹtsɪz");
    assert_eq!(ipa(&g.word("cobalt's", false)), "koʊbɔlts");
    assert_eq!(ipa(&g.word("womens'", false)), "wɪmənz");
    assert_eq!(ipa(&g.word("silicons'", false)), "sɪləkənz");

    // Hyphenated compounds split first so exact dictionary parts (`grandmother's`, `safes`)
    // win, while OOV possessive parts still recover their stem (`born-silicon's`, `sub-womens'`).
    assert_eq!(ipa(&g.word("great-grandmother's", false)), "gɹeɪtgɹændmʌðɚz");
    assert_eq!(ipa(&g.word("fail-safes", false)), "feɪlseɪfs");
    assert_eq!(ipa(&g.word("born-silicon's", false)), "bɔɹnsɪləkənz");
    assert_eq!(ipa(&g.word("sub-womens'", false)), "sʌbwɪmənz");

    // Non-possessive words stay on `main`'s dictionary/rule behavior (regressions from broader
    // `-s`/`-ed` stripping reviews).
    assert_eq!(ipa(&g.word("hayseed", false)), "heɪsid");
    assert_eq!(ipa(&g.word("bargees", false)), "bɑɹdʒiz");
    assert_eq!(ipa(&g.word("'bargees'", false)), "bɑɹdʒiz");
    assert_eq!(ipa(&g.word("prised", false)), "pɹaɪsd");
    assert_eq!(ipa(&g.word("seined", false)), "seɪnd");
    assert_eq!(ipa(&g.word("teared", false)), "tiɹd");
    assert_eq!(ipa(&g.word("consorts", false)), "kɑnsɔɹts");

    // Without a loaded dictionary, rule fallback stays unchanged
    assert_eq!(ipa(&EnglishG2P::new().word("silicon's", false)), "saɪlaɪkɑns");
}
