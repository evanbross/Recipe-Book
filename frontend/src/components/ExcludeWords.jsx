/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-sonnet-5-6 | 2026-12-28
import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import toast from 'react-hot-toast'
import { getExcludeWords, saveExcludeWords } from '../api/client'
import styles from './ExcludeWords.module.css'

/** The household's words that keep a recipe out of a bulk import, saved as they are changed.
 *  Shows nothing where the backend has no such list. */
export default function ExcludeWords({ onSaved }) {
  const qc = useQueryClient()
  const { data: words } = useQuery({ queryKey: ['excludeWords'], queryFn: getExcludeWords, retry: false })
  const [typed, setTyped] = useState('')

  const save = useMutation({
    mutationFn: (next) => saveExcludeWords(next),
    onSuccess: (saved) => {
      qc.setQueryData(['excludeWords'], saved)
      qc.invalidateQueries({ queryKey: ['siteImports'] })
      if (onSaved) onSaved()
    },
    onError: () => toast.error('Could not save the excluded words'),
  })

  if (!words) return null

  const add = (event) => {
    event.preventDefault()
    const added = typed.split(',').map(word => word.trim()).filter(Boolean)
    if (!added.length) return
    save.mutate([...words, ...added], { onSuccess: () => setTyped('') })
  }

  return (
    <div className={styles.wrap}>
      <form className={styles.row} onSubmit={add}>
        <label className={styles.field}>
          Leave out titles with
          <input className="input" value={typed} placeholder="mushroom, broccoli" onChange={e => setTyped(e.target.value)} />
        </label>
        <button type="submit" className={styles.add} disabled={!typed.trim() || save.isPending}>Exclude</button>
      </form>
      {words.length > 0 && (
        <ul className={styles.words}>
          {words.map(word => (
            <li key={word} className={styles.word}>
              {word}
              <button type="button" aria-label={`Stop excluding ${word}`} disabled={save.isPending} onClick={() => save.mutate(words.filter(other => other !== word))}>×</button>
            </li>
          ))}
        </ul>
      )}
    </div>
  )
}
