import React, { useState } from 'react';
import './TourPanel.css';

/**
 * The guided tour: a chapter list, or the open lesson with its exercise.
 *
 * All state that outlives a lesson (which lessons are done, the learner's
 * files) lives in the Playground; this component only renders and reports
 * clicks.
 */
function TourPanel({
  tour,
  lessonId,          // open lesson, or null for the overview
  done,              // ids of completed lessons
  checkResult,       // null | { ok: true } | { ok: false, error?, unmet? }
  showingSolution,
  isChecking,
  onOpen,            // (lessonId | null) => void
  onCheck,
  onToggleSolution,
  onReset,
  onShowExamples,
}) {
  const [hintsShown, setHintsShown] = useState({});
  const lesson = lessonId ? tour.lessons[lessonId] : null;

  if (!lesson) {
    const next = tour.order.find((id) => !done.includes(id)) || tour.order[0];
    return (
      <div className="tour-panel">
        <div className="tour-header">
          <h2 className="tour-title">A tour of VibeLang</h2>
          <p className="tour-subtitle">{tour.summary}</p>
          <div className="tour-progress">
            <div className="tour-progress-bar">
              <div className="tour-progress-fill" style={{ width: `${(100 * done.length) / tour.order.length}%` }} />
            </div>
            <span className="tour-progress-text">{done.length} / {tour.order.length}</span>
          </div>
          <button className="tour-primary-btn" onClick={() => onOpen(next)}>
            {done.length === 0 ? 'Start the tour' : done.length === tour.order.length ? 'Start again' : 'Continue'}
          </button>
        </div>

        <div className="tour-chapters">
          {tour.chapters.map((chapter) => (
            <div key={chapter.id} className="tour-chapter">
              <div className="tour-chapter-title">{chapter.title}</div>
              {chapter.lessons.map((id) => {
                const item = tour.lessons[id];
                return (
                  <button key={id} className="tour-lesson-row" onClick={() => onOpen(id)}>
                    <span className={`tour-lesson-mark ${done.includes(id) ? 'done' : ''}`}>
                      {done.includes(id) ? '✓' : item.number}
                    </span>
                    <span className="tour-lesson-row-text">
                      <span className="tour-lesson-row-title">{item.title}</span>
                      <span className="tour-lesson-row-summary">{item.summary}</span>
                    </span>
                  </button>
                );
              })}
            </div>
          ))}
        </div>

        <button className="tour-link-btn tour-examples-link" onClick={onShowExamples}>
          Standalone examples
        </button>
      </div>
    );
  }

  const index = tour.order.indexOf(lesson.id);
  const previous = tour.order[index - 1];
  const next = tour.order[index + 1];
  const shown = hintsShown[lesson.id] || 0;
  const hints = lesson.exercise.hints;
  // A check result describes the learner's version, not the solution on screen.
  const result = showingSolution ? null : checkResult;

  return (
    <div className="tour-panel">
      <div className="tour-lesson-nav">
        <button className="tour-link-btn" onClick={() => onOpen(null)}>All lessons</button>
        <span className="tour-lesson-count">Lesson {lesson.number} of {tour.order.length}</span>
      </div>

      <div className="tour-lesson">
        <h2 className="tour-lesson-title">
          {done.includes(lesson.id) && <span className="tour-lesson-mark done inline">{'✓'}</span>}
          {lesson.title}
        </h2>
        <p className="tour-lesson-summary">{lesson.summary}</p>

        {lesson.sections.map(([label, text], i) => (
          <p key={i} className="tour-section">
            <span className={`tour-section-label tour-label-${label.toLowerCase()}`}>{label}</span>
            {text}
          </p>
        ))}

        <div className="tour-exercise">
          <div className="tour-exercise-label">Your turn</div>
          <p className="tour-exercise-prompt">{lesson.exercise.prompt}</p>

          {hints.slice(0, shown).map((hint, i) => (
            <p key={i} className="tour-hint">{hint}</p>
          ))}

          {result && result.ok && (
            <p className="tour-result tour-result-ok">
              That is it. {next ? 'Run it, listen, then move on.' : 'You have finished the tour.'}
            </p>
          )}
          {result && !result.ok && result.error && (
            <p className="tour-result tour-result-error">The project does not run yet: {result.error}</p>
          )}
          {result && !result.ok && result.unmet && (
            <p className="tour-result tour-result-miss">
              Not yet: {result.unmet.join(', ')} {result.unmet.length > 1 ? 'do' : 'does'} not match the goal.
            </p>
          )}

          <div className="tour-actions">
            <button className="tour-primary-btn" onClick={onCheck} disabled={isChecking || showingSolution}>
              {isChecking ? 'Checking...' : 'Check'}
            </button>
            {shown < hints.length && (
              <button
                className="tour-secondary-btn"
                onClick={() => setHintsShown((state) => ({ ...state, [lesson.id]: shown + 1 }))}
              >
                {shown === 0 ? 'Hint' : 'Another hint'}
              </button>
            )}
            <button className="tour-secondary-btn" onClick={onToggleSolution}>
              {showingSolution ? 'Back to my version' : 'Solution'}
            </button>
            <button className="tour-secondary-btn" onClick={onReset} disabled={showingSolution}>
              Reset
            </button>
          </div>
          {showingSolution && (
            <p className="tour-solution-note">
              You are looking at one possible solution. Run plays it; your own version is kept.
            </p>
          )}
        </div>
      </div>

      <div className="tour-footer">
        <button className="tour-secondary-btn" onClick={() => onOpen(previous)} disabled={!previous}>
          Previous
        </button>
        <button
          className={checkResult?.ok || done.includes(lesson.id) ? 'tour-primary-btn' : 'tour-secondary-btn'}
          onClick={() => onOpen(next)}
          disabled={!next}
        >
          Next lesson
        </button>
      </div>
    </div>
  );
}

export default TourPanel;
