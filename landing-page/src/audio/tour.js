/**
 * Tour logic that needs no UI: routes, saved progress and lesson checks.
 */

const ROUTE = '#/playground/tour/';
const STORAGE_KEY = 'vibelang.tour.v1';

export const tourHref = (lessonId) => ROUTE + encodeURIComponent(lessonId);

/** The lesson id in a location hash, or null when the hash is not a tour route. */
export function lessonFromHash(hash, tour) {
  if (!hash.startsWith(ROUTE)) return null;
  let id = '';
  try { id = decodeURIComponent(hash.slice(ROUTE.length)); } catch { /* malformed escape */ }
  return tour.lessons[id] ? id : tour.order[0];
}

/** Saved state: which lessons are done and the learner's edited files per lesson. */
export function loadProgress(storage = globalThis.localStorage) {
  try {
    const saved = JSON.parse(storage.getItem(STORAGE_KEY) || '{}');
    return { done: Array.isArray(saved.done) ? saved.done : [], drafts: saved.drafts && typeof saved.drafts === 'object' ? saved.drafts : {} };
  } catch {
    return { done: [], drafts: {} };
  }
}

export function saveProgress(progress, storage = globalThis.localStorage) {
  try { storage.setItem(STORAGE_KEY, JSON.stringify(progress)); } catch { /* private mode or full: keep working in memory */ }
}

/** The files to show for a lesson: the learner's draft if it still fits the lesson, else the starter. */
export function lessonFiles(lesson, progress) {
  const draft = progress.drafts[lesson.id];
  const names = Object.keys(lesson.starter);
  const fits = draft && names.every((name) => typeof draft[name] === 'string') && Object.keys(draft).length === names.length;
  return fits ? { ...draft } : { ...lesson.starter };
}

/**
 * Compare a learner's evaluated project with the lesson's solution.
 *
 * `learner` and `solution` are summaries from evaluateProject; `files` are the
 * learner's sources. Returns the descriptions of everything that does not
 * match yet (empty when the exercise is solved).
 */
export function unmetChecks(checks, learner, solution, files) {
  const unmet = [];
  for (const check of checks) {
    if (check.same && learner[check.same] !== solution[check.same]) unmet.push(check.what);
    if (check.same_prefix) {
      const keys = new Set([...Object.keys(learner), ...Object.keys(solution)].filter((key) => key.startsWith(check.same_prefix)));
      if ([...keys].some((key) => learner[key] !== solution[key])) unmet.push(check.what);
    }
    if (check.source && !(files[check.source] || '').includes(check.includes)) unmet.push(check.what);
  }
  return unmet;
}
