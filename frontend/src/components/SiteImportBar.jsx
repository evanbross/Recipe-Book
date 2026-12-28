/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-sonnet-5-6 | 2026-12-28
import { useEffect, useRef } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import toast from 'react-hot-toast'
import { stopSiteImport } from '../api/client'
import { useSiteImports } from '../api/useSiteImports'
import styles from './SiteImportBar.module.css'

/** Along the bottom of every page while a site import runs: how far it has got, and Stop. */
export default function SiteImportBar() {
  const qc = useQueryClient()
  const { data: sites } = useSiteImports()
  const active = sites?.find(site => site.running)
  const added = active?.running.added
  const lastActive = useRef(null)

  // New recipes are waiting for review.
  useEffect(() => {
    if (added) qc.invalidateQueries({ queryKey: ['emailCandidates'] })
  }, [added, qc])

  // Says how a run ended, on whichever page the user is by then.
  useEffect(() => {
    if (active) {
      lastActive.current = active.id
      return
    }
    const ended = sites?.find(site => site.id === lastActive.current)
    lastActive.current = null
    if (ended?.message) {
      toast(ended.message, { duration: 8000 })
      qc.invalidateQueries({ queryKey: ['emailCandidates'] })
    }
  }, [active, sites, qc])

  const stop = useMutation({
    mutationFn: (id) => stopSiteImport(id),
    onSuccess: () => qc.invalidateQueries({ queryKey: ['siteImports'] }),
    onError: () => toast.error('Could not stop the import'),
  })

  if (!active) return null
  const { limit, checked, stopping } = active.running

  return (
    <div className={styles.bar} role="status">
      <div className={styles.text}>
        <strong>Importing {new URL(active.url).hostname}</strong>
        <span>{added} of {limit} recipes sent to review · {checked} pages checked · {active.pending} still to check</span>
      </div>
      <progress className={styles.progress} value={added} max={limit} aria-label="Recipes imported this run" />
      <button type="button" className={styles.stop} disabled={stopping || stop.isPending} onClick={() => stop.mutate(active.id)}>
        {stopping ? 'Stopping…' : 'Stop'}
      </button>
    </div>
  )
}
