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
import { useMutation, useQueryClient } from '@tanstack/react-query'
import toast from 'react-hot-toast'
import { forgetSiteImport, resumeSiteImport, startSiteImport, stopSiteImport } from '../api/client'
import { useSiteImports } from '../api/useSiteImports'
import styles from './SiteImport.module.css'

const MAX_LIMIT = 500

const failureText = (error, fallback) => {
  const detail = error?.response?.data?.detail
  if (Array.isArray(detail)) return detail[0]?.msg ?? fallback
  return detail || fallback
}

/** Starts an import of a whole website (or one section of it) and lists the earlier ones, each
 *  of which can carry on where it stopped. */
export default function SiteImport() {
  const qc = useQueryClient()
  const { data: sites = [], error } = useSiteImports()
  const [url, setUrl] = useState('')
  const [limit, setLimit] = useState('50')
  const running = sites.some(site => site.running)

  const refresh = () => qc.invalidateQueries({ queryKey: ['siteImports'] })
  const act = useMutation({
    mutationFn: (action) => action(),
    onSuccess: refresh,
    onError: (e) => {
      toast.error(failureText(e, 'That did not work'))
      refresh()
    },
  })

  const withLimit = (send) => {
    const recipes = Number(limit)
    if (!Number.isInteger(recipes) || recipes < 1 || recipes > MAX_LIMIT) {
      toast.error(`Choose between 1 and ${MAX_LIMIT} recipes per run.`)
      return
    }
    act.mutate(() => send(recipes))
  }

  if (error?.response?.status === 404) {
    return <p className={styles.hint}>Importing a site needs the Rust backend.</p>
  }

  return (
    <div className={styles.wrap}>
      <label className={styles.field}>
        Site or section address
        <input
          className="input"
          type="url"
          placeholder="https://www.example.com/category/soups/"
          value={url}
          onChange={e => setUrl(e.target.value)}
        />
      </label>
      <p className={styles.hint}>
        A bare site address imports the whole site; a longer one, only that section. Only pages with
        complete recipe data are taken, and they wait in the review queue until you keep them.
      </p>
      <div className={styles.row}>
        <label className={styles.limit}>
          Recipes per run
          <input className={`input ${styles.number}`} type="number" min="1" max={MAX_LIMIT} value={limit} onChange={e => setLimit(e.target.value)} />
        </label>
        <button
          type="button"
          className="btn btn-primary"
          disabled={!url.trim() || running || act.isPending}
          onClick={() => withLimit(recipes => startSiteImport({ url: url.trim(), limit: recipes }))}
        >
          Start import
        </button>
      </div>

      {sites.length > 0 && (
        <ul className={styles.list}>
          {sites.map(site => (
            <li key={site.id} className={styles.site}>
              <div className={styles.details}>
                <span className={styles.url}>{site.url}</span>
                <span className={styles.hint}>
                  {site.added} sent to review · {site.pending} still to check · {site.duplicate} already had
                  {' '}· {site.skipped} skipped · {site.failed} failed
                </span>
                <span className={styles.hint}>{site.running ? 'Running…' : site.message}</span>
              </div>
              <div className={styles.row}>
                {site.running ? (
                  <button type="button" className={styles.action} disabled={site.running.stopping} onClick={() => act.mutate(() => stopSiteImport(site.id))}>
                    Stop
                  </button>
                ) : (
                  <>
                    <button type="button" className={styles.action} disabled={running || act.isPending} onClick={() => withLimit(recipes => resumeSiteImport(site.id, { limit: recipes }))}>
                      Resume
                    </button>
                    <button
                      type="button"
                      className={styles.action}
                      disabled={act.isPending}
                      onClick={() => {
                        if (window.confirm(`Forget the record of ${site.url}? Recipes stay, but importing it again starts from the beginning.`)) {
                          act.mutate(() => forgetSiteImport(site.id))
                        }
                      }}
                    >
                      Forget
                    </button>
                  </>
                )}
              </div>
            </li>
          ))}
        </ul>
      )}
    </div>
  )
}
