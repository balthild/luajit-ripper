//! Self-tests for the integration test support harness.

mod support;

mod corpus {
    use std::path::PathBuf;

    use crate::support::{Rng, is_full, sample};

    fn numbered(count: usize) -> Vec<PathBuf> {
        (0..count)
            .map(|index| PathBuf::from(format!("{index}.ljbc")))
            .collect()
    }

    #[test]
    fn a_sample_is_the_size_that_was_asked_for() {
        let files = numbered(1000);
        for size in [1, 4, 128, 999] {
            assert_eq!(sample(&files, size, &mut Rng::new(1)).len(), size);
        }
    }

    #[test]
    fn a_sample_of_everything_is_everything() {
        let files = numbered(10);
        let mut rng = Rng::new(7);
        assert_eq!(sample(&files, 10, &mut rng), files);
        assert_eq!(sample(&files, 0, &mut rng), files);
        assert_eq!(sample(&files, 99, &mut rng), files);
    }

    #[test]
    fn a_sample_is_a_subset_of_the_corpus() {
        let files = numbered(1000);
        let picked = sample(&files, 333, &mut Rng::new(42));
        // No dump is drawn twice...
        let mut unique = picked.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), picked.len(), "a dump was drawn twice");
        // ...every one of them comes from the corpus...
        assert!(picked.iter().all(|path| files.contains(path)));
        // ...and they are handed over in path order.
        assert_eq!(picked, unique);
    }

    #[test]
    fn a_seed_pins_the_sample() {
        let files = numbered(1000);
        let picked = |seed| sample(&files, 64, &mut Rng::new(seed));
        assert_eq!(picked(2026), picked(2026));
        assert_ne!(picked(2026), picked(2027));
    }

    #[test]
    fn only_zero_and_full_ask_for_the_whole_corpus() {
        assert!(is_full("0"));
        assert!(is_full("full"));
        assert!(is_full(" FULL "));
        assert!(!is_full("1"));
        assert!(!is_full("128"));
        assert!(!is_full(""));
    }
}

mod rng {
    use crate::support::Rng;

    /// The first values a seed produces.
    fn sequence(seed: u64, count: usize) -> Vec<u64> {
        let mut rng = Rng::new(seed);
        (0..count).map(|_| rng.next()).collect()
    }

    #[test]
    fn a_seed_pins_the_sequence() {
        assert_eq!(sequence(2026, 8), sequence(2026, 8));
        assert_ne!(sequence(2026, 8), sequence(2027, 8));
    }

    #[test]
    fn a_step_in_the_seed_changes_most_of_the_bits() {
        // The default seed is a clock reading, so two runs a nanosecond apart
        // have to land somewhere else entirely. A state that only counted would
        // hand back values that differ by one, which is exactly the failure this
        // guards against, so what is looked at is how much of the output moves
        // when the seed moves.
        let mut flipped = 0u32;
        let mut pairs = 0u32;
        for seed in 0..64u64 {
            let before = Rng::new(seed).next();
            let after = Rng::new(seed + 1).next();
            flipped += (before ^ after).count_ones();
            pairs += 1;
        }

        let average = flipped / pairs;
        assert!(
            average > 24,
            "nearby seeds differ in only {average} of 64 bits on average"
        );
    }

    #[test]
    fn successive_values_are_not_evenly_spaced() {
        // Same idea one step further in: a counter, or anything equally weak,
        // steps by the same amount every time.
        let values = sequence(1, 32);
        let steps: Vec<u64> = values
            .windows(2)
            .map(|pair| pair[1].wrapping_sub(pair[0]))
            .collect();
        let first = steps[0];
        assert!(
            steps.iter().any(|step| *step != first),
            "every step of the sequence was the same"
        );
    }

    #[test]
    fn a_value_stays_below_the_bound_it_was_given() {
        let mut rng = Rng::new(7);
        for bound in [1, 2, 3, 1000] {
            for _ in 0..100 {
                assert!(rng.below(bound) < bound, "bound {bound}");
            }
        }
    }

    #[test]
    fn a_short_sequence_does_not_repeat_a_value() {
        // Not something a generator this size promises in general, but a repeat
        // inside a short run would mean the state barely moves.
        let values = sequence(42, 64);
        let mut unique = values.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), values.len(), "a value came up twice");
    }
}
