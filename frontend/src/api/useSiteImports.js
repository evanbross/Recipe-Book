/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-sonnet-5-6 | 2026-12-28
import { useQuery } from '@tanstack/react-query'
import { getSiteImports } from './client'

const WHILE_RUNNING_MS = 3000

/** The household's site imports, shared by the import form and the progress bar. It asks again
 *  only while one is running. */
export function useSiteImports() {
  return useQuery({
    queryKey: ['siteImports'],
    queryFn: getSiteImports,
    retry: false,
    refetchInterval: (query) => (query.state.data?.some(site => site.running) ? WHILE_RUNNING_MS : false),
  })
}
