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
import { Link2, X } from 'lucide-react'
import { addSourceAlias, deleteSourceAlias, getRecipeSources, getSourceAliases } from '../api/client'
import settingsStyles from '../pages/Settings.module.css'
import styles from './SourceAliases.module.css'

const ALIASES_KEY = ['sourceAliases']

/** Settings section: other names a recipe source goes by ("jeff phillips" is Smoking Meat). */
export default function SourceAliases() {
  const qc = useQueryClient()
  const { data: aliases } = useQuery({ queryKey: ALIASES_KEY, queryFn: getSourceAliases })
  const { data: sources } = useQuery({ queryKey: ['recipeSources'], queryFn: getRecipeSources })
  const [alias, setAlias] = useState('')
  const [source, setSource] = useState('')

  // Adding an alias renames recipes and merges tags, so everything showing them is stale.
  const refresh = () => qc.invalidateQueries()

  const add = useMutation({
    mutationFn: addSourceAlias,
    onSuccess: (saved) => {
      setAlias('')
      setSource('')
      toast.success(`${saved.alias} is now ${saved.source} (${saved.renamed} recipes renamed)`)
      refresh()
    },
    onError: (err) => toast.error(err.response?.data?.detail?.[0]?.msg ?? 'Could not save the alias'),
  })

  const remove = useMutation({
    mutationFn: deleteSourceAlias,
    onSuccess: refresh,
    onError: () => toast.error('Could not remove the alias'),
  })

  const handleAdd = (event) => {
    event.preventDefault()
    if (alias.trim() && source.trim()) add.mutate({ alias: alias.trim(), source: source.trim() })
  }

  return (
    <section className={settingsStyles.section}>
      <h2 className={settingsStyles.sectionTitle}><Link2 size={17} /> Source aliases</h2>
      <div className={settingsStyles.card}>
        <p className={styles.note}>
          Count an author or other name as a source. Recipes you already have are renamed too;
          removing an alias doesn&apos;t rename them back.
        </p>
        <form className={styles.form} onSubmit={handleAdd}>
          <label className={styles.field}>
            Name
            <input className="input" value={alias} maxLength={100} placeholder="J. Kenji Lopez-Alt" onChange={e => setAlias(e.target.value)} />
          </label>
          <label className={styles.field}>
            Is really
            <input className="input" value={source} maxLength={100} placeholder="seriouseats.com" list="known-sources" onChange={e => setSource(e.target.value)} />
          </label>
          <datalist id="known-sources">
            {sources?.map(name => <option key={name} value={name} />)}
          </datalist>
          <button type="submit" className="btn btn-secondary" disabled={add.isPending || !alias.trim() || !source.trim()}>Add</button>
        </form>
        {aliases?.length > 0 && (
          <ul className={styles.list} aria-label="Aliases">
            {aliases.map(item => (
              <li key={item.id} className={styles.row}>
                <span>{item.alias} → <strong>{item.source}</strong></span>
                <button type="button" className={styles.remove} aria-label={`Remove alias ${item.alias}`} disabled={remove.isPending} onClick={() => remove.mutate(item.id)}>
                  <X size={14} />
                </button>
              </li>
            ))}
          </ul>
        )}
      </div>
    </section>
  )
}
