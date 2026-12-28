//! Скорость работы и прогноз, сколько осталось, — по скользящей средней.
//!
//! Данные приходят рывками: порция в 64 МБ, пачка мелких файлов, пауза на запись. Средняя с самого
//! начала от них дёргается, а настоящую смену скорости замечает слишком поздно. Здесь недавнее весит
//! больше старого, а показанный остаток между замерами просто идёт к нулю по часам.

/// Не чаще чем раз в столько секунд.
const STEP: f64 = 0.5;
/// Раньше прогноз был бы гаданием.
const WARM_UP: f64 = 3.0;
/// За какое время забывается старая скорость: половина прошедшего, но в этих пределах. Долгой работе
/// важнее ровный прогноз, короткой — быстро понять, что всё изменилось.
const MEMORY: (f64, f64) = (20.0, 120.0);
/// За какое время показанный остаток догоняет расчётный: пятнадцатая его часть, но в этих пределах.
const SETTLE: (f64, f64) = (3.0, 30.0);

#[derive(Default)]
pub struct Pace {
    /// Начало наблюдений и прошлый замер, в секундах.
    start: Option<f64>,
    last: f64,
    done: u64,
    total: u64,
    /// Скользящая средняя (байт в секунду) и сколько веса в ней уже набралось.
    rate: f64,
    weight: f64,
    left: Option<f64>,
}

impl Pace {
    /// К моменту `now` (в секундах от любого начала) сделано `done` из `total`.
    pub fn feed(&mut self, now: f64, done: u64, total: u64) {
        let Some(start) = self.start.filter(|_| done >= self.done) else {
            // Первый замер или работа началась заново.
            *self = Pace { start: Some(now), last: now, done, total, ..Default::default() };
            return;
        };
        let dt = now - self.last;
        if dt < STEP {
            return;
        }
        // Пока не сделано ничего, скорости нет: это подготовка, а не медленная работа.
        if self.weight == 0.0 && done == self.done {
            self.start = Some(now);
            self.last = now;
            return;
        }
        let memory = ((now - start) / 2.0).clamp(MEMORY.0, MEMORY.1);
        let w = 1.0 - (-dt / memory).exp();
        self.rate += ((done - self.done) as f64 / dt - self.rate) * w;
        self.weight += (1.0 - self.weight) * w;
        if total != self.total {
            self.left = None;
        }
        (self.last, self.done, self.total) = (now, done, total);

        let speed = self.rate / self.weight;
        if now - start < WARM_UP || speed < 1.0 || done >= total {
            self.left = None;
            return;
        }
        let expected = (total - done) as f64 / speed;
        self.left = Some(match self.left {
            Some(shown) => {
                let shown = (shown - dt).max(0.0);
                let settle = (shown / 15.0).clamp(SETTLE.0, SETTLE.1);
                shown + (expected - shown) * (1.0 - (-dt / settle).exp())
            }
            None => expected,
        });
    }

    /// Байт в секунду.
    pub fn speed(&self) -> Option<u64> {
        (self.weight > 0.0).then(|| (self.rate / self.weight).round() as u64)
    }

    /// Сколько секунд осталось; `None`, пока оценивать рано.
    pub fn left(&self) -> Option<u64> {
        self.left.map(|s| s.round() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: f64 = 1048576.0;

    /// Прогнать работу: `speed(t)` — МБ/с в момент `t`, готовое видно порциями по `portion` МБ.
    /// Для каждой четверти секунды — (время, прогноз, прежний прогноз по средней с начала).
    fn run(total_mb: f64, portion: f64, speed: impl Fn(f64) -> f64) -> Vec<(f64, Option<f64>, f64)> {
        let (mut p, mut t, mut real, mut out) = (Pace::default(), 0.0, 0.0, Vec::new());
        while real < total_mb {
            let done = (real / portion).floor() * portion;
            p.feed(t, (done * MB) as u64, (total_mb * MB) as u64);
            out.push((t, p.left, (total_mb - done) * t / done.max(0.001)));
            real += speed(t) * 0.25;
            t += 0.25;
        }
        out
    }

    /// Самый большой скачок прогноза за секунду (сверх секунды, прошедшей по часам) после `from`, в
    /// долях. Последние секунды не считаются: там и секунда — большая доля.
    fn jump(seen: &[(f64, f64)], from: f64) -> f64 {
        let end = seen.last().unwrap().0 - 15.0;
        let after: Vec<_> = seen.iter().filter(|s| s.0 >= from && s.0 < end).collect();
        after.windows(5).map(|w| (w[4].1 - (w[0].1 - 1.0)).abs() / w[0].1.max(20.0)).fold(0.0, f64::max)
    }

    fn both(r: &[(f64, Option<f64>, f64)]) -> (Vec<(f64, f64)>, Vec<(f64, f64)>) {
        (r.iter().filter_map(|x| Some((x.0, x.1?))).collect(), r.iter().map(|x| (x.0, x.2)).collect())
    }

    #[test]
    fn portions_do_not_shake_the_forecast() {
        // Архив в 121 ГБ на жёстком диске: 45 МБ/с, ход виден порциями по 64 МБ.
        let r = run(124_000.0, 64.0, |_| 45.0);
        let (new, old) = both(&r);
        assert!(jump(&old, 10.0) > 0.10, "прежний прогноз и правда скакал: {}", jump(&old, 10.0));
        assert!(jump(&new, 10.0) < 0.03, "новый скачет: {}", jump(&new, 10.0));
        for (t, left) in new.iter().filter(|x| x.0 > 60.0) {
            let real = 124_000.0 / 45.0 - t;
            assert!((left - real).abs() < real * 0.1 + 5.0, "на {t} с прогноз {left}, на деле {real}");
        }
    }

    #[test]
    fn uneven_speed_is_smoothed() {
        // Большие файлы вперемешку с мелкими: скорость то 60, то 10 МБ/с.
        let r = run(60_000.0, 16.0, |t| if t % 20.0 < 14.0 { 60.0 } else { 10.0 });
        let (new, _) = both(&r);
        assert!(jump(&new, 60.0) < 0.03, "{}", jump(&new, 60.0));
        let real = r.last().unwrap().0;
        for (t, left) in new.iter().filter(|x| x.0 > 120.0) {
            assert!((left - (real - t)).abs() < (real - t) * 0.25 + 10.0, "на {t} с прогноз {left}, на деле {}", real - t);
        }
    }

    #[test]
    fn a_real_change_is_noticed() {
        // Сначала запись идёт в память (500 МБ/с), потом — на диск (40 МБ/с).
        let r = run(20_000.0, 1.0, |t| if t < 10.0 { 500.0 } else { 40.0 });
        let at = |t: f64| r.iter().find(|x| x.0 >= t).unwrap();
        let real = r.last().unwrap().0 - 150.0;
        let (_, new, old) = at(150.0);
        assert!((new.unwrap() - real).abs() < real * 0.2, "прогноз {new:?}, на деле {real}");
        assert!((old - real).abs() > real * 0.35, "средняя с начала ошибалась сильнее: {old}");
    }

    #[test]
    fn preparation_is_not_slowness_and_restart_is_seen() {
        let mut p = Pace::default();
        for i in 0..40 {
            p.feed(i as f64, 0, 1000 << 20);
        }
        assert_eq!((p.speed(), p.left()), (None, None));
        for i in 0..20u64 {
            p.feed(40.0 + i as f64, i * (10 << 20), 1000 << 20);
        }
        assert_eq!(p.speed().unwrap() >> 20, 10);
        assert!((78..=84).contains(&p.left().unwrap()), "{:?}", p.left());
        p.feed(60.0, 0, 1000 << 20);
        assert_eq!((p.speed(), p.left()), (None, None));
    }

    #[test]
    fn nothing_left_at_the_end() {
        let mut p = Pace::default();
        for i in 0..=10u64 {
            p.feed(i as f64, i * 100, 1000);
        }
        assert_eq!(p.left(), None);
    }
}
